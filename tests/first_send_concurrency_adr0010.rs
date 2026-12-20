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

struct MultiPaneHub {
    threads: Vec<CreateThreadSpec>,
    sides: Vec<CreateSideChatSpec>,
    replies: VecDeque<Result<HubResponse, String>>,
}

impl HubClient for MultiPaneHub {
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

#[test]
fn stale_pane_dismiss_preserves_newer_reservation_and_stale_retry_blocks_blind_enter() {
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let dismiss = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);
    let path = std::env::temp_dir().join(format!("penguins-cas-race-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let mut hub = MultiPaneHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::new(),
    };

    // 1. Pane A triggers an unconfirmed New chat launch; Pane B opens and observes the warning.
    let mut pane_a = ThreadPane::new_with_state(
        "a".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane_a.sync_initial(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: None,
        reason: "ack lost".into(),
    }));
    pane_a.handle_paste("important prompt");
    pane_a.handle_key(enter, &mut hub).unwrap();

    let mut pane_b = ThreadPane::new_with_state(
        "b".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane_b.sync_initial(&mut hub).unwrap();

    // Pane A restores (Alt+R), updating the on-disk record to awaiting_review=false.
    pane_a.handle_key(restore, &mut hub).unwrap();
    let disk_after_restore = WorkspaceState::load_from_path(&path).unwrap();
    let key = "delivery-new:5:local:p1";
    let expected_disk = disk_after_restore.get_draft(key).to_owned();
    assert!(!expected_disk.is_empty());

    // Stale Pane B presses Alt+D against the old awaiting_review=true snapshot: CAS must refuse
    // to delete Pane A's newer record!
    pane_b.handle_key(dismiss, &mut hub).unwrap();
    assert!(render_text(&mut pane_b).contains("changed in another pane"));
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(key),
        expected_disk
    );

    // 2. Side chat stale retry after another pane already completed the retry:
    // Both side_a and side_b observe an unconfirmed Side chat with fork target `fork-old`.
    let side_path =
        std::env::temp_dir().join(format!("penguins-cas-side-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&side_path);
    let mut side_a = ThreadPane::new_with_state(
        "sa".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&side_path),
    );
    side_a.apply_snapshot(snap());
    side_a.open_new_side_chat(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: Some("fork-old".into()),
        reason: "lost ack".into(),
    }));
    side_a.handle_paste("side retry");
    side_a.handle_key(enter, &mut hub).unwrap();

    // side_a restores via Alt+R (awaiting_review=false) and side_b loads that exact state so
    // both panes hold the retry prompt and stale `fork-old` target in memory.
    side_a.handle_key(restore, &mut hub).unwrap();
    let mut side_b = ThreadPane::new_with_state(
        "sb".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&side_path),
    );
    side_b.apply_snapshot(snap());
    side_b.open_new_side_chat(&mut hub).unwrap();
    assert_eq!(side_b.side_chat.composer.text(), "side retry");

    // side_a completes the retry cleanly (clears delivery key and `fork-old` target on disk).
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "fork-old".into(),
    }));
    side_a.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2);

    // Now stale side_b presses Enter: CAS detects disk changed, preserves draft, clears stale
    // `fork-old` target, and blocks BOTH first and second blind Enter!
    side_b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2, "stale retry must not dispatch");
    assert_eq!(side_b.side_chat.composer.text(), "side retry");
    assert!(render_text(&mut side_b).contains("already resolved"));
    assert!(side_b.side_chat.pending_target_by_parent.is_empty());

    // Second blind Enter STILL blocked until explicit Alt+D (or editing the draft).
    side_b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2, "blind second Enter must stay blocked");

    // Explicit Alt+D clears the local stale-retry gate; next Enter sends as a fresh fork (no fork-old).
    side_b.handle_key(dismiss, &mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "fork-fresh".into(),
    }));
    side_b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 3);
    assert_eq!(hub.sides[2].target_thread_id, None);

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&side_path);
}

#[test]
fn target_only_retry_archive_cleanup_and_attempt_id_aba_all_use_atomic_cas() {
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let mut hub = MultiPaneHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::new(),
    };

    // 1. Target-only retry (SideChatDeliveryFailed leaves persisted target with NO delivery record):
    // Pane A completes retry; stale Pane B loses CAS, clears old target, and blocks blind Enter.
    let target_path =
        std::env::temp_dir().join(format!("penguins-cas-target-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&target_path);
    let mut a = ThreadPane::new_with_state(
        "a".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&target_path),
    );
    a.apply_snapshot(snap());
    a.open_new_side_chat(&mut hub).unwrap();
    hub.replies
        .push_back(Ok(HubResponse::SideChatDeliveryFailed {
            env_id: "local".into(),
            target_thread_id: "fork-target-only".into(),
            reason: "rate limited".into(),
        }));
    a.handle_paste("retry target only");
    a.handle_key(enter, &mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&target_path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-target-only")
    );

    // Pane B loads the target-only state before Pane A completes.
    let mut b = ThreadPane::new_with_state(
        "b".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&target_path),
    );
    b.apply_snapshot(snap());
    b.open_new_side_chat(&mut hub).unwrap();

    // Pane A completes retry -> clears `fork-target-only` on disk.
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "fork-target-only".into(),
    }));
    a.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2);

    // Stale Pane B tries Enter -> CAS checks side_target (expected Some("fork-target-only") vs
    // disk None), refuses to dispatch, clears local target, and blocks blind second Enter!
    b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2, "stale target-only retry must not send");
    assert_eq!(b.side_chat.composer.text(), "retry target only");
    assert!(b.side_chat.pending_target_by_parent.is_empty());
    assert!(render_text(&mut b).contains("already resolved"));
    b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.sides.len(), 2, "second blind Enter must stay blocked");

    // 2. Stale archive/delete cleanup cannot resurrect a completed delivery record.
    let arch_path =
        std::env::temp_dir().join(format!("penguins-cas-arch-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&arch_path);
    let mut p1 = ThreadPane::new_with_state(
        "p1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&arch_path),
    );
    p1.apply_snapshot(snap());
    p1.open_new_side_chat(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: Some("fork-arch".into()),
        reason: "dropped".into(),
    }));
    p1.handle_paste("archive race");
    p1.handle_key(enter, &mut hub).unwrap();

    // Stale pane p2 caches the unconfirmed delivery record with `fork-arch`.
    let mut p2 = ThreadPane::new_with_state(
        "p2".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&arch_path),
    );
    p2.apply_snapshot(snap());

    // p1 completes the retry (clearing delivery record + target on disk).
    p1.handle_key(restore, &mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "fork-arch".into(),
    }));
    p1.handle_key(enter, &mut hub).unwrap();
    let side_key = "delivery-side-new:5:local:t1";
    assert!(
        WorkspaceState::load_from_path(&arch_path)
            .unwrap()
            .get_draft(side_key)
            .is_empty()
    );

    // Stale p2 runs archive cleanup for `fork-arch`; CAS must NOT resurrect the deleted record.
    p2.modal = Some(penguins::tui::modals::Modal::ArchiveDelete(
        penguins::tui::modals::ArchiveDeleteModal::new(
            "local".into(),
            "fork-arch".into(),
            "Archived Side".into(),
            Vec::new(),
        ),
    ));
    p2.handle_key(enter, &mut hub).unwrap();
    assert!(
        WorkspaceState::load_from_path(&arch_path)
            .unwrap()
            .get_draft(side_key)
            .is_empty(),
        "stale archive cleanup must not resurrect completed delivery record"
    );

    // 3. ABA attempt_id isolation: while Pane A's CreateSideChat is in flight, Pane B restores
    // and retries the EXACT same prompt & operation IDs, leaving Pane B's second reservation
    // STILL IN FLIGHT on disk (identical fields except `attempt_id`) when Pane A's late response
    // arrives! Pane A's CAS must fail SOLELY because `attempt_id` differs.
    struct AbaHub {
        state_path: std::path::PathBuf,
        interleave_b: bool,
        b_in_flight_json: Option<String>,
        calls: Vec<CreateSideChatSpec>,
    }
    impl HubClient for AbaHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::GetSidebarSnapshot => {
                    Ok(HubResponse::Sidebar(SidebarSnapshot::default()))
                }
                HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
                HubRequest::SubscribeThread { thread_id, .. }
                | HubRequest::SubscribeSideChat { thread_id, .. } => {
                    Ok(HubResponse::Thread(thread_id.map(|_| snap())))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(spec)) => {
                    self.calls.push(spec);
                    if self.interleave_b {
                        self.interleave_b = false;
                        let mut b_pane = ThreadPane::new_with_state(
                            "aba-b".into(),
                            "local".into(),
                            Some("t1".into()),
                            Some("p1".into()),
                            &Config::default(),
                            WorkspaceState::for_path(&self.state_path),
                        );
                        b_pane.apply_snapshot(snap());
                        b_pane.open_new_side_chat(self).unwrap();
                        b_pane
                            .handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT), self)
                            .unwrap();
                        b_pane
                            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), self)
                            .unwrap();
                        // Pane B's in-flight reservation is STILL on disk; now deliver Pane A's
                        // late response!
                        return Ok(HubResponse::SideChatDeliveryFailed {
                            env_id: "local".into(),
                            target_thread_id: "fork-late-a".into(),
                            reason: "late error from A".into(),
                        });
                    }
                    // Snapshot Pane B's in-flight reservation and return Ok (no-op arm) so B's
                    // in-flight reservation stays untouched on disk while A's response runs.
                    self.b_in_flight_json = WorkspaceState::load_from_path(&self.state_path)
                        .ok()
                        .map(|s| s.get_draft("delivery-side-new:5:local:t1").to_owned());
                    Ok(HubResponse::Ok)
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let aba_path =
        std::env::temp_dir().join(format!("penguins-cas-aba-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&aba_path);
    let mut aba_hub = AbaHub {
        state_path: aba_path.clone(),
        interleave_b: true,
        b_in_flight_json: None,
        calls: Vec::new(),
    };
    let mut aba_a = ThreadPane::new_with_state(
        "aba-a".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&aba_path),
    );
    aba_a.apply_snapshot(snap());
    aba_a.open_new_side_chat(&mut aba_hub).unwrap();
    aba_a.handle_paste("same prompt aba");
    aba_a.handle_key(enter, &mut aba_hub).unwrap();
    assert_eq!(aba_hub.calls.len(), 2);
    assert_eq!(aba_hub.calls[0].command_id, aba_hub.calls[1].command_id);
    assert_eq!(
        aba_hub.calls[0].client_message_id,
        aba_hub.calls[1].client_message_id
    );
    let b_expected = aba_hub.b_in_flight_json.unwrap();
    assert!(b_expected.contains("Launch in progress"));
    let final_disk = WorkspaceState::load_from_path(&aba_path).unwrap();
    assert_eq!(
        final_disk.get_draft(side_key),
        b_expected,
        "Pane A's late response must lose CAS solely on attempt_id while B is still in flight"
    );
    assert_eq!(final_disk.get_pending_side_chat_target("local", "t1"), None);
    assert!(render_text(&mut aba_a).contains("changed in another pane"));

    // 4. Concurrent navigation clear + newer draft preservation during in-flight response.
    struct InterleaveNavAndDraftHub {
        state_path: std::path::PathBuf,
        inject_target_on_sub: bool,
        inject_draft_on_create: bool,
    }
    impl HubClient for InterleaveNavAndDraftHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::GetSidebarSnapshot => {
                    Ok(HubResponse::Sidebar(SidebarSnapshot::default()))
                }
                HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
                HubRequest::SubscribeSideChat { thread_id, .. } => {
                    if self.inject_target_on_sub && thread_id.is_none() {
                        self.inject_target_on_sub = false;
                        // Another pane persists a target-only failure during SubscribeSideChat!
                        let mut other = WorkspaceState::for_path(&self.state_path);
                        other.set_pending_side_chat_target("local", "t1", Some("fork-concurrent"));
                        other.save_default().unwrap();
                    }
                    Ok(HubResponse::Thread(thread_id.map(|_| snap())))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(_)) => {
                    if self.inject_draft_on_create {
                        self.inject_draft_on_create = false;
                        // Another pane writes a new draft while Pane A's create is in flight!
                        let mut other = WorkspaceState::for_path(&self.state_path);
                        other.set_draft(
                            WorkspaceState::draft_new_side_key("local", "t1"),
                            "newer draft from pane B",
                        );
                        other.save_default().unwrap();
                    }
                    Ok(HubResponse::CreatedThread {
                        env_id: "local".into(),
                        thread_id: "side-created".into(),
                    })
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let nav_path =
        std::env::temp_dir().join(format!("penguins-cas-nav-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&nav_path);
    let mut nav_hub = InterleaveNavAndDraftHub {
        state_path: nav_path.clone(),
        inject_target_on_sub: true,
        inject_draft_on_create: false,
    };
    let mut nav_pane = ThreadPane::new_with_state(
        "nav".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&nav_path),
    );
    nav_pane.apply_snapshot(snap());
    nav_pane.open_new_side_chat(&mut nav_hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&nav_path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-concurrent"),
        "open_new_side_chat flush must not erase a newer target written during SubscribeSideChat"
    );

    // Clear target for clean draft-preservation check.
    let mut clean = WorkspaceState::for_path(&nav_path);
    clean.set_pending_side_chat_target("local", "t1", None);
    clean.save_default().unwrap();
    nav_hub.inject_draft_on_create = true;
    let mut draft_pane = ThreadPane::new_with_state(
        "dp".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&nav_path),
    );
    draft_pane.apply_snapshot(snap());
    draft_pane.open_new_side_chat(&mut nav_hub).unwrap();
    draft_pane.handle_paste("submitted prompt");
    draft_pane.handle_key(enter, &mut nav_hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&nav_path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_side_key("local", "t1")),
        "newer draft from pane B",
        "late CreatedThread response must not erase a draft saved after reservation"
    );

    let _ = std::fs::remove_file(&target_path);
    let _ = std::fs::remove_file(&arch_path);
    let _ = std::fs::remove_file(&aba_path);
    let _ = std::fs::remove_file(&nav_path);
}

#[test]
fn failure_preserves_newer_draft_nav_guards_in_flight_retry_and_stale_cache_never_recreates_target()
{
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let path = std::env::temp_dir().join(format!("penguins-cas-extra-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&path);

    // 1. Definitive failure (HubResponse::Error) must NOT overwrite a newer draft written while
    // in flight.
    struct ErrorDraftHub {
        state_path: std::path::PathBuf,
    }
    impl HubClient for ErrorDraftHub {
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
                HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
                HubRequest::SubscribeThread { thread_id, .. }
                | HubRequest::SubscribeSideChat { thread_id, .. } => {
                    Ok(HubResponse::Thread(thread_id.map(|_| snap())))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateThread(_)) => {
                    let mut other = WorkspaceState::for_path(&self.state_path);
                    other.set_draft(
                        WorkspaceState::draft_new_key("local", Some("p1")),
                        "newer draft from B",
                    );
                    other.save_default().unwrap();
                    Ok(HubResponse::Error("rejected".into()))
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let mut err_hub = ErrorDraftHub {
        state_path: path.clone(),
    };
    let mut pane = ThreadPane::new_with_state(
        "err-a".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut err_hub).unwrap();
    pane.handle_paste("older failed prompt");
    pane.handle_key(enter, &mut err_hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_key("local", Some("p1"))),
        "newer draft from B"
    );

    // 2. Selecting an existing Side chat in Pane B while Pane A has an active in-flight retry for
    // that fork must NOT clear the target or cause Pane A's completion CAS to fail.
    let retry_path =
        std::env::temp_dir().join(format!("penguins-cas-inflight-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&retry_path);
    struct InFlightSelectHub {
        state_path: std::path::PathBuf,
        first_call: bool,
        calls: Vec<CreateSideChatSpec>,
    }
    impl HubClient for InFlightSelectHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::GetSidebarSnapshot => {
                    Ok(HubResponse::Sidebar(SidebarSnapshot::default()))
                }
                HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
                HubRequest::SubscribeThread { thread_id, .. }
                | HubRequest::SubscribeSideChat { thread_id, .. } => {
                    Ok(HubResponse::Thread(thread_id.map(|_| snap())))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(spec)) => {
                    self.calls.push(spec);
                    if self.first_call {
                        self.first_call = false;
                        return Ok(HubResponse::CreateUnconfirmed {
                            env_id: "local".into(),
                            target_thread_id: Some("fork-live".into()),
                            reason: "ack lost".into(),
                        });
                    }
                    // While Pane A's retry is in flight, Pane B opens `fork-live`.
                    let mut b = ThreadPane::new_with_state(
                        "sel-b".into(),
                        "local".into(),
                        Some("t1".into()),
                        Some("p1".into()),
                        &Config::default(),
                        WorkspaceState::for_path(&self.state_path),
                    );
                    b.apply_snapshot(snap());
                    b.select_side_chat(Some("fork-live".into()), self).unwrap();
                    Ok(HubResponse::CreatedThread {
                        env_id: "local".into(),
                        thread_id: "fork-live".into(),
                    })
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let mut sel_hub = InFlightSelectHub {
        state_path: retry_path.clone(),
        first_call: true,
        calls: Vec::new(),
    };
    let mut sel_a = ThreadPane::new_with_state(
        "sel-a".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&retry_path),
    );
    sel_a.apply_snapshot(snap());
    sel_a.open_new_side_chat(&mut sel_hub).unwrap();
    sel_a.handle_paste("retry live");
    sel_a.handle_key(enter, &mut sel_hub).unwrap();
    sel_a.handle_key(restore, &mut sel_hub).unwrap();
    sel_a.handle_key(enter, &mut sel_hub).unwrap();
    // Pane A's completion CAS must succeed and clear `delivery-side-new` cleanly!
    let disk_after = WorkspaceState::load_from_path(&retry_path).unwrap();
    assert!(
        disk_after
            .get_draft("delivery-side-new:5:local:t1")
            .is_empty()
    );
    assert_eq!(disk_after.get_pending_side_chat_target("local", "t1"), None);
    assert_eq!(sel_a.side_chat.selected_id.as_deref(), Some("fork-live"));

    // 3. Stale cached target in `pending_target_by_parent` must NOT recreate a cleared target when
    // disk has a draft but no target/delivery record.
    let cache_path =
        std::env::temp_dir().join(format!("penguins-cas-cache-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&cache_path);
    let mut disk_init = WorkspaceState::for_path(&cache_path);
    disk_init.set_draft(
        WorkspaceState::draft_new_side_key("local", "t1"),
        "draft with cleared target",
    );
    disk_init.save_default().unwrap();

    let mut cache_hub = MultiPaneHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::CreatedThread {
            env_id: "local".into(),
            thread_id: "fresh-fork".into(),
        })]),
    };
    let mut stale_pane = ThreadPane::new_with_state(
        "stale".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&cache_path),
    );
    stale_pane.apply_snapshot(snap());
    stale_pane
        .side_chat
        .pending_target_by_parent
        .insert(("local".into(), "t1".into()), "fork-stale".into());
    stale_pane.open_new_side_chat(&mut cache_hub).unwrap();
    assert!(stale_pane.side_chat.pending_target_by_parent.is_empty());
    stale_pane.handle_key(enter, &mut cache_hub).unwrap();
    assert_eq!(cache_hub.sides.len(), 1);
    assert_eq!(cache_hub.sides[0].target_thread_id, None);

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&retry_path);
    let _ = std::fs::remove_file(&cache_path);
}

#[test]
fn unscoped_new_chat_alt_r_and_nav_check_disk_draft_emptiness_under_lock() {
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);

    // 1. Unscoped New chat (`project_id: None`) restores rejected prompt under `new::local::_`
    // and never clears a scoped pane's independent `new::local::p1` draft.
    let unscoped_path =
        std::env::temp_dir().join(format!("penguins-cas-unscoped-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&unscoped_path);
    let scoped_key = WorkspaceState::draft_new_key("local", Some("p1"));
    let mut seed_scoped = WorkspaceState::for_path(&unscoped_path);
    seed_scoped.set_draft(scoped_key.clone(), "scoped p1 draft stays");
    seed_scoped.save_default().unwrap();
    let mut hub = MultiPaneHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::Error("rejected".into()))]),
    };
    let mut unscoped = ThreadPane::new_with_state(
        "u1".into(),
        "local".into(),
        None,
        None,
        &Config::default(),
        WorkspaceState::for_path(&unscoped_path),
    );
    unscoped.sync_initial(&mut hub).unwrap();
    unscoped.handle_paste("unscoped rejected prompt");
    unscoped.handle_key(enter, &mut hub).unwrap();
    let unscoped_key = WorkspaceState::draft_new_key("local", None);
    let unscoped_disk = WorkspaceState::load_from_path(&unscoped_path).unwrap();
    assert_eq!(
        unscoped_disk.get_draft(&unscoped_key),
        "unscoped rejected prompt"
    );
    assert_eq!(
        unscoped_disk.get_draft(&scoped_key),
        "scoped p1 draft stays",
        "unscoped fallback launch must not clear scoped project draft"
    );

    // 2. Alt+R checks disk draft emptiness under the same lock as clearing awaiting_review.
    let altr_path =
        std::env::temp_dir().join(format!("penguins-cas-altr-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&altr_path);
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: None,
        reason: "ack lost".into(),
    }));
    let mut pane = ThreadPane::new_with_state(
        "r1".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&altr_path),
    );
    pane.sync_initial(&mut hub).unwrap();
    pane.handle_paste("uncertain prompt");
    pane.handle_key(enter, &mut hub).unwrap();
    assert!(pane.composer.text().is_empty());

    // Another pane writes a draft on disk, AND an unrelated workspace save refreshes this pane's
    // cached WorkspaceState while its local editor stays empty. Even the FIRST Alt+R press must
    // require disk draft == "" under the lock, refusing to overwrite the peer draft!
    let mut other = WorkspaceState::for_path(&altr_path);
    other.set_draft(
        WorkspaceState::draft_new_key("local", Some("p1")),
        "newer draft from B",
    );
    other.save_default().unwrap();
    pane.state.reload_preserving_dirty().unwrap();
    assert_eq!(
        pane.state
            .get_draft(&WorkspaceState::draft_new_key("local", Some("p1"))),
        "newer draft from B"
    );
    assert!(pane.composer.text().is_empty());

    // Pressing Alt+R twice must keep the peer draft intact (loading it into the composer on the
    // first conflict so neither press overwrites it or clears awaiting_review).
    pane.handle_key(restore, &mut hub).unwrap();
    assert_eq!(pane.composer.text(), "newer draft from B");
    pane.handle_key(restore, &mut hub).unwrap();
    let disk_after_r = WorkspaceState::load_from_path(&altr_path).unwrap();
    assert_eq!(
        disk_after_r.get_draft(&WorkspaceState::draft_new_key("local", Some("p1"))),
        "newer draft from B",
        "repeated Alt+R must not overwrite newer draft saved on disk"
    );
    assert!(
        disk_after_r
            .get_draft("delivery-new:5:local:p1")
            .contains("\"awaiting_review\":true")
    );

    // 3. New Side chat navigation CAS includes disk draft emptiness under the lock.
    let nav_draft_path =
        std::env::temp_dir().join(format!("penguins-cas-navdraft-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&nav_draft_path);
    let mut init_st = WorkspaceState::for_path(&nav_draft_path);
    init_st.set_pending_side_chat_target("local", "t1", Some("fork-keep"));
    init_st.save_default().unwrap();

    // Load into pane_nav BEFORE another pane writes a draft for `fork-keep`.
    let mut pane_nav = ThreadPane::new_with_state(
        "n1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&nav_draft_path),
    );
    pane_nav.apply_snapshot(snap());
    // Simulate another pane saving a draft after pane_nav loaded the empty-draft state, and
    // verify both open_new_side_chat and select_side_chat(None) keep `fork-keep` intact.
    let mut peer = WorkspaceState::for_path(&nav_draft_path);
    peer.set_draft(
        WorkspaceState::draft_new_side_key("local", "t1"),
        "draft written concurrently",
    );
    peer.save_default().unwrap();
    pane_nav.open_new_side_chat(&mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&nav_draft_path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-keep")
    );
    pane_nav.select_side_chat(None, &mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&nav_draft_path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-keep")
    );

    // 4. First-send reservation must NOT delete a newer peer draft saved at the SAME key
    // (both New chat and New Side chat).
    let same_key_path =
        std::env::temp_dir().join(format!("penguins-cas-samekey-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&same_key_path);
    let mut pa = ThreadPane::new_with_state(
        "sk-a".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&same_key_path),
    );
    pa.sync_initial(&mut hub).unwrap();
    pa.handle_paste("draft from A");
    pa.flush_workspace_state().unwrap();
    let mut pb = WorkspaceState::for_path(&same_key_path);
    pb.set_draft(
        WorkspaceState::draft_new_key("local", Some("p1")),
        "newer draft from B",
    );
    pb.save_default().unwrap();
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "t-a".into(),
    }));
    pa.handle_key(enter, &mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&same_key_path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_key("local", Some("p1"))),
        "newer draft from B",
        "New chat reservation must preserve newer peer draft at the same key"
    );

    let mut sa = ThreadPane::new_with_state(
        "sk-sa".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&same_key_path),
    );
    sa.apply_snapshot(snap());
    sa.open_new_side_chat(&mut hub).unwrap();
    sa.handle_paste("side draft from A");
    sa.flush_workspace_state().unwrap();
    let mut sb = WorkspaceState::for_path(&same_key_path);
    sb.set_draft(
        WorkspaceState::draft_new_side_key("local", "t1"),
        "newer side draft from B",
    );
    sb.save_default().unwrap();
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "side-a".into(),
    }));
    sa.handle_key(enter, &mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&same_key_path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_side_key("local", "t1")),
        "newer side draft from B",
        "New Side chat reservation must preserve newer peer draft at the same key"
    );

    let _ = std::fs::remove_file(&unscoped_path);
    let _ = std::fs::remove_file(&altr_path);
    let _ = std::fs::remove_file(&nav_draft_path);
    let _ = std::fs::remove_file(&same_key_path);
}
