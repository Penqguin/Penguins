use penguins::config::Config;
use penguins::protocol::{
    CreateThreadSpec, HubClient, HubEvent, HubRequest, HubResponse, InteractionMode, RuntimeMode,
    SidebarProjectNode, ThreadCommand, ThreadMeta, ThreadSnapshotData, TranscriptMessage,
};
use penguins::requests::Request;
use penguins::tui::thread_pane::{PaneFocus, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Duration;

fn catalog_entry(env: &str) -> penguins::protocol::ModelCatalogEntry {
    penguins::protocol::ModelCatalogEntry {
        instance_id: env.into(),
        provider_name: "Codex".into(),
        slug: "example".into(),
        display_name: "Example".into(),
        options: vec![],
    }
}

struct Hub(
    Result<HubResponse, String>,
    Vec<SidebarProjectNode>,
    Option<CreateThreadSpec>,
);

impl HubClient for Hub {
    fn request(&mut self, request: HubRequest) -> Result<HubResponse, String> {
        match request {
            HubRequest::ListModels { env_id } => {
                Ok(HubResponse::Models(vec![catalog_entry(&env_id)]))
            }
            HubRequest::SubscribeThread { .. } => self.0.clone(),
            HubRequest::ListProjects { env_id } => Ok(HubResponse::Projects(
                self.1
                    .iter()
                    .filter(|p| p.env_id == env_id)
                    .cloned()
                    .collect(),
            )),
            HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec)) => {
                self.2 = Some(spec);
                Ok(HubResponse::Ok)
            }
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn snapshot(env: &str) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: env.into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: "Previous thread".into(),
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
        },
        project_root: String::new(),
        messages: vec![TranscriptMessage {
            id: "m1".into(),
            role: "assistant".into(),
            text: "Previous transcript message".into(),
            run_id: None,
            streaming: false,
        }],
        activity: vec![],
        pending_requests: vec![Request::ApprovalRequest {
            id: "approval".into(),
            kind: "command".into(),
            prompt: None,
            reason: None,
            options: None,
        }],
        queued_messages: vec![],
        context_usage: None,
        attention: Default::default(),
    }
}

fn pane() -> ThreadPane {
    ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        penguins::state::WorkspaceState::in_memory(),
    )
}

#[test]
fn a_failed_switch_preserves_the_previous_transcript_and_request() {
    for reply in [
        Ok(HubResponse::Error("Thread unavailable".into())),
        Err("Hub disconnected".into()),
    ] {
        let mut pane = pane();
        pane.apply_snapshot(snapshot("local"));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area()))
            .unwrap();

        let mut hub = Hub(reply, vec![], None);
        let result = pane.switch_thread("remote".into(), Some("t1".into()), None, &mut hub);
        assert!(result.is_err());
        pane.apply_hub_event(HubEvent::ThreadUpdated(snapshot("remote")), &mut hub)
            .unwrap();
        assert_eq!(pane.snapshot.as_ref().unwrap().meta.env_id, "local");
        assert!(pane.request_card.is_some());
        terminal
            .draw(|frame| pane.render(frame, frame.area()))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Previous transcript message"));
    }
}

#[test]
fn draft_and_deferred_request_stay_with_their_environment() {
    let mut pane = pane();
    let mut hub = Hub(
        Ok(HubResponse::Thread(Some(snapshot("local")))),
        vec![],
        None,
    );
    pane.apply_snapshot(snapshot("local"));
    pane.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(pane.request_card.is_none());
    pane.handle_paste("local draft");

    hub.0 = Ok(HubResponse::Thread(Some(snapshot("remote"))));
    pane.switch_thread("remote".into(), Some("t1".into()), None, &mut hub)
        .unwrap();
    assert!(pane.composer.text().is_empty());
    assert_eq!(pane.focus, PaneFocus::RequestCard);
    pane.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    pane.handle_paste("remote draft");

    hub.0 = Ok(HubResponse::Thread(Some(snapshot("local"))));
    pane.switch_thread("local".into(), Some("t1".into()), None, &mut hub)
        .unwrap();
    assert_eq!(pane.composer.text(), "local draft");
    assert!(pane.request_card.is_none());

    hub.0 = Ok(HubResponse::Thread(Some(snapshot("remote"))));
    pane.switch_thread("remote".into(), Some("t1".into()), None, &mut hub)
        .unwrap();
    assert_eq!(pane.composer.text(), "remote draft");
    assert!(pane.request_card.is_none());
}

#[test]
fn new_thread_drafts_are_independent_across_environments() {
    let mut pane = pane();
    let mut hub = Hub(Ok(HubResponse::Thread(None)), vec![], None);
    pane.switch_thread("local".into(), None, Some("p1".into()), &mut hub)
        .unwrap();
    pane.handle_paste("local new thread draft");

    pane.switch_thread("remote".into(), None, Some("p1".into()), &mut hub)
        .unwrap();
    assert!(pane.composer.text().is_empty());
    pane.handle_paste("remote new thread draft");
    pane.apply_hub_event(HubEvent::ThreadUpdated(snapshot("remote")), &mut hub)
        .unwrap();
    assert!(pane.snapshot.is_none());

    pane.switch_thread("local".into(), None, Some("p1".into()), &mut hub)
        .unwrap();
    assert_eq!(pane.composer.text(), "local new thread draft");
}

#[test]
fn an_empty_project_loads_its_root_from_the_target_environment() {
    let mut pane = pane();
    let mut previous = snapshot("local");
    previous.meta.runtime_mode = RuntimeMode::ApprovalRequired;
    pane.apply_snapshot(previous);
    pane.models = vec![catalog_entry("local")];
    let remote = SidebarProjectNode {
        env_id: "remote".into(),
        id: "p1".into(),
        title: "Remote Project".into(),
        workspace_root: "/work/remote-project".into(),
        threads: vec![],
    };
    let mut hub = Hub(Ok(HubResponse::Thread(None)), vec![remote], None);

    pane.switch_thread("remote".into(), None, Some("p1".into()), &mut hub)
        .unwrap();
    assert_eq!(pane.project_root, "/work/remote-project");
    pane.composer.set_draft("Continue in the new project");
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    let spec = hub.2.unwrap();
    assert_eq!(spec.project_root, "/work/remote-project");
    assert_eq!(spec.model.unwrap().instance_id, "remote");
    assert_eq!(spec.runtime_mode, RuntimeMode::ApprovalRequired);
}

#[test]
fn lost_reply_requires_explicit_review_in_both_composers() {
    #[derive(Default)]
    struct LostReply(Vec<String>);
    impl HubClient for LostReply {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::ThreadCommand(ThreadCommand::SendMessage {
                    client_message_id, ..
                }) => {
                    self.0.push(client_message_id.unwrap());
                    Err("lost reply".into())
                }
                HubRequest::ReconcileSend {
                    client_message_id, ..
                } => {
                    assert_eq!(Some(&client_message_id), self.0.last());
                    Err("offline".into())
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }
    for side in [false, true] {
        let mut p = pane();
        let mut hub = LostReply::default();
        p.side_chat.focused = side;
        p.side_chat.open = side;
        p.side_chat.selected_id = side.then(|| "child".to_owned());
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
        p.handle_paste("original");
        p.handle_key(enter, &mut hub).unwrap();
        assert_eq!(hub.0.len(), 1);
        p.handle_paste("new draft");
        p.handle_key(enter, &mut hub).unwrap();
        p.handle_key(restore, &mut hub).unwrap();
        assert_eq!(hub.0.len(), 1);
        let composer = if side {
            &mut p.side_chat.composer
        } else {
            &mut p.composer
        };
        assert_eq!(composer.text(), "new draft");
        composer.composer.set_text("");
        p.handle_key(restore, &mut hub).unwrap();
        assert_eq!(hub.0.len(), 1);
        p.handle_key(enter, &mut hub).unwrap();
        assert_eq!(hub.0.len(), 2);
        assert_ne!(hub.0[0], hub.0[1]);
    }
}

fn temp_state_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "penguins-first-send-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn render_text(pane: &mut ThreadPane) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| pane.render(frame, frame.area()))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn new_chat_uncertain_send_preserves_ids_across_restart_and_blocks_duplicates() {
    use penguins::state::WorkspaceState;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct CreateHub {
        calls: Vec<CreateThreadSpec>,
        replies: VecDeque<Result<HubResponse, String>>,
    }
    impl HubClient for CreateHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::ListModels { env_id } => {
                    Ok(HubResponse::Models(vec![catalog_entry(&env_id)]))
                }
                HubRequest::SubscribeThread {
                    thread_id, env_id, ..
                } => Ok(HubResponse::Thread(thread_id.map(|_| snapshot(&env_id)))),
                HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec)) => {
                    self.calls.push(spec);
                    self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let dismiss = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);
    let clear = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    for (label, first_reply) in [
        (
            "unconfirmed",
            Ok(HubResponse::CreateUnconfirmed {
                env_id: "local".into(),
                target_thread_id: None,
                reason: "timeout".into(),
            }),
        ),
        ("ipc-drop", Err("lost ipc reply".into())),
    ] {
        let path = temp_state_path(label);
        let mut hub = CreateHub::default();
        let make_pane = |state_path: &std::path::Path, hub: &mut CreateHub| {
            let mut p = ThreadPane::new_with_state(
                "pane".into(),
                "local".into(),
                None,
                Some("p1".into()),
                &Config::default(),
                WorkspaceState::for_path(state_path),
            );
            p.switch_thread("local".into(), None, Some("p1".into()), hub)
                .unwrap();
            p
        };

        let mut p = make_pane(&path, &mut hub);
        hub.replies.push_back(first_reply);
        p.handle_paste("launch prompt");
        p.handle_key(enter, &mut hub).unwrap();
        assert_eq!(hub.calls.len(), 1);
        let first_cmd = hub.calls[0].command_id.clone().unwrap();
        let first_msg = hub.calls[0].client_message_id.clone().unwrap();
        assert!(!first_cmd.is_empty() && !first_msg.is_empty());
        assert!(p.composer.text().is_empty());

        // Cold restart: uncertain prompt stays out of editable composer and blocks Enter.
        let mut restarted = make_pane(&path, &mut hub);
        assert!(restarted.composer.text().is_empty());
        assert!(render_text(&mut restarted).contains("Alt+R"));
        restarted.handle_paste("unrelated draft");
        restarted.handle_key(enter, &mut hub).unwrap();
        assert_eq!(
            hub.calls.len(),
            1,
            "immediate Enter must not duplicate launch"
        );
        assert_eq!(restarted.composer.text(), "unrelated draft");

        // Alt+R refuses to overwrite a non-empty composer.
        restarted.handle_key(restore, &mut hub).unwrap();
        assert_eq!(hub.calls.len(), 1);
        assert_eq!(restarted.composer.text(), "unrelated draft");

        // Clearing composer via Ctrl+C then Alt+R restores original prompt with duplicate-risk notice.
        restarted.handle_key(clear, &mut hub).unwrap();
        restarted.handle_key(restore, &mut hub).unwrap();
        assert_eq!(hub.calls.len(), 1);
        assert_eq!(restarted.composer.text(), "launch prompt");
        assert!(render_text(&mut restarted).contains("duplicate"));

        // Second restart after Alt+R (before Enter) keeps BOTH restored prompt and operation IDs.
        let mut after_review = make_pane(&path, &mut hub);
        assert_eq!(after_review.composer.text(), "launch prompt");
        hub.replies.push_back(Ok(HubResponse::CreatedThread {
            env_id: "local".into(),
            thread_id: "t-created".into(),
        }));
        after_review.handle_key(enter, &mut hub).unwrap();
        assert_eq!(hub.calls.len(), 2);
        assert_eq!(hub.calls[1].command_id.as_deref(), Some(first_cmd.as_str()));
        assert_eq!(
            hub.calls[1].client_message_id.as_deref(),
            Some(first_msg.as_str())
        );
        assert_eq!(after_review.thread_id.as_deref(), Some("t-created"));

        // Alt+D dismisses an uncertain send and next launch gets fresh IDs.
        let _ = std::fs::remove_file(&path);
    }

    // Dismiss flow + definitive error preserves editable draft without Alt+R gate.
    let path = temp_state_path("dismiss-and-definitive");
    let mut hub = CreateHub::default();
    let mut p = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    p.switch_thread("local".into(), None, Some("p1".into()), &mut hub)
        .unwrap();
    hub.replies.push_back(Err("lost reply".into()));
    p.handle_paste("abandoned");
    p.handle_key(enter, &mut hub).unwrap();
    let abandoned_cmd = hub.calls[0].command_id.clone().unwrap();
    p.handle_key(dismiss, &mut hub).unwrap();
    assert!(p.composer.text().is_empty());

    // Definitive failure stays editable and allows immediate Enter retry.
    hub.replies
        .push_back(Ok(HubResponse::Error("Model unavailable".into())));
    p.handle_paste("fresh prompt");
    p.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 2);
    assert_ne!(
        hub.calls[1].command_id.as_deref(),
        Some(abandoned_cmd.as_str())
    );
    assert_eq!(p.composer.text(), "fresh prompt");
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "t-ok".into(),
    }));
    p.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 3);
    assert_eq!(p.thread_id.as_deref(), Some("t-ok"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn new_side_chat_uncertain_send_preserves_ids_and_target_across_restart() {
    use penguins::protocol::CreateSideChatSpec;
    use penguins::state::WorkspaceState;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct SideHub {
        calls: Vec<CreateSideChatSpec>,
        replies: VecDeque<Result<HubResponse, String>>,
    }
    impl HubClient for SideHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            match req {
                HubRequest::ListModels { env_id } => {
                    Ok(HubResponse::Models(vec![catalog_entry(&env_id)]))
                }
                HubRequest::SubscribeThread {
                    thread_id, env_id, ..
                } => Ok(HubResponse::Thread(thread_id.map(|_| snapshot(&env_id)))),
                HubRequest::SubscribeSideChat {
                    thread_id, env_id, ..
                } => Ok(HubResponse::Thread(thread_id.map(|_| snapshot(&env_id)))),
                HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(spec)) => {
                    self.calls.push(spec);
                    self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let dismiss = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);
    let clear = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    let path = temp_state_path("side-uncertain");
    let mut hub = SideHub::default();
    let mut p = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    p.apply_snapshot(snapshot("local"));
    p.open_new_side_chat(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: Some("fork-1".into()),
        reason: "fork reply dropped".into(),
    }));
    p.handle_paste("side prompt");
    p.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 1);
    assert_eq!(hub.calls[0].target_thread_id, None);
    let first_cmd = hub.calls[0].command_id.clone().unwrap();
    let first_msg = hub.calls[0].client_message_id.clone().unwrap();
    assert!(p.side_chat.composer.text().is_empty());

    // Cold restart preserves pending target, operation IDs, and blocks blind Enter.
    let mut restarted = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    restarted
        .switch_thread(
            "local".into(),
            Some("t1".into()),
            Some("p1".into()),
            &mut hub,
        )
        .unwrap();
    // Re-opening New Side chat must NOT wipe pending target when draft is empty.
    restarted.open_new_side_chat(&mut hub).unwrap();
    assert!(restarted.side_chat.new_mode);
    assert!(restarted.side_chat.composer.text().is_empty());
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-1")
    );
    assert!(render_text(&mut restarted).contains("Alt+R"));

    restarted.handle_paste("new side draft");
    restarted.handle_key(enter, &mut hub).unwrap();
    assert_eq!(
        hub.calls.len(),
        1,
        "immediate Enter must not duplicate side chat"
    );
    assert_eq!(restarted.side_chat.composer.text(), "new side draft");

    restarted.handle_key(restore, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 1);
    assert_eq!(restarted.side_chat.composer.text(), "new side draft");

    restarted.handle_key(clear, &mut hub).unwrap();
    restarted.handle_key(restore, &mut hub).unwrap();
    assert_eq!(restarted.side_chat.composer.text(), "side prompt");

    // IPC drop on retry STILL keeps fork-1 and operation identity across another restart.
    hub.replies.push_back(Err("lost ipc reply".into()));
    restarted.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 2);
    assert_eq!(hub.calls[1].target_thread_id.as_deref(), Some("fork-1"));
    assert_eq!(hub.calls[1].command_id.as_deref(), Some(first_cmd.as_str()));
    assert_eq!(
        hub.calls[1].client_message_id.as_deref(),
        Some(first_msg.as_str())
    );
    assert!(restarted.side_chat.composer.text().is_empty());
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        Some("fork-1")
    );

    // Dismissing clears the uncertain warning AND matching pending target so next send forks fresh.
    restarted.handle_key(dismiss, &mut hub).unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "t1"),
        None
    );
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "side-2".into(),
    }));
    restarted.handle_paste("fresh side chat");
    restarted.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 3);
    assert_eq!(hub.calls[2].target_thread_id, None);
    assert_ne!(hub.calls[2].command_id.as_deref(), Some(first_cmd.as_str()));
    assert_eq!(restarted.side_chat.selected_id.as_deref(), Some("side-2"));

    // Definitive SideChatDeliveryFailed still keeps target and editable draft for immediate Enter.
    restarted.open_new_side_chat(&mut hub).unwrap();
    hub.replies
        .push_back(Ok(HubResponse::SideChatDeliveryFailed {
            env_id: "local".into(),
            target_thread_id: "fork-def".into(),
            reason: "rate limited".into(),
        }));
    restarted.handle_paste("definitive retry");
    restarted.handle_key(enter, &mut hub).unwrap();
    assert_eq!(restarted.side_chat.composer.text(), "definitive retry");
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "fork-def".into(),
    }));
    restarted.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.calls.len(), 5);
    assert_eq!(hub.calls[4].target_thread_id.as_deref(), Some("fork-def"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn first_send_write_ahead_escape_dismiss_after_restore_reconcile_and_subscribe_fail() {
    use penguins::protocol::{
        CreateSideChatSpec, CreateThreadSpec, SendDispatchResult, SidebarSnapshot,
    };
    use penguins::state::WorkspaceState;
    use std::collections::VecDeque;

    struct Phase3ReviewHub {
        state_path: std::path::PathBuf,
        in_flight_snapshot: Option<String>,
        create_threads: Vec<CreateThreadSpec>,
        create_sides: Vec<CreateSideChatSpec>,
        reconcile_calls: Vec<(String, String)>,
        reconcile_confirms: bool,
        fail_next_side_subscribe: bool,
        replies: VecDeque<Result<HubResponse, String>>,
    }
    impl HubClient for Phase3ReviewHub {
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
                HubRequest::ListModels { env_id } => {
                    Ok(HubResponse::Models(vec![catalog_entry(&env_id)]))
                }
                HubRequest::SubscribeThread {
                    thread_id, env_id, ..
                } => Ok(HubResponse::Thread(thread_id.map(|_| snapshot(&env_id)))),
                HubRequest::SubscribeSideChat {
                    thread_id, env_id, ..
                } => {
                    if self.fail_next_side_subscribe && thread_id.is_some() {
                        self.fail_next_side_subscribe = false;
                        return Err("subscribe side failed".into());
                    }
                    Ok(HubResponse::Thread(thread_id.map(|_| snapshot(&env_id))))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec)) => {
                    self.in_flight_snapshot = std::fs::read_to_string(&self.state_path).ok();
                    self.create_threads.push(spec);
                    self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
                }
                HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(spec)) => {
                    self.in_flight_snapshot = std::fs::read_to_string(&self.state_path).ok();
                    self.create_sides.push(spec);
                    self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
                }
                HubRequest::ReconcileSend {
                    env_id,
                    thread_id,
                    client_message_id,
                    text,
                } => {
                    self.reconcile_calls
                        .push((thread_id.clone(), client_message_id.clone()));
                    if self.reconcile_confirms {
                        Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                            thread_id,
                            client_message_id,
                            queued: false,
                        }))
                    } else {
                        Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                            env_id,
                            thread_id,
                            client_message_id,
                            text,
                            reason: "not found".into(),
                        }))
                    }
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let restore = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let dismiss = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);
    let clear = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let path = std::env::temp_dir().join(format!(
        "penguins-phase3-review-{}.json",
        std::process::id()
    ));
    let crash_path =
        std::env::temp_dir().join(format!("penguins-phase3-crash-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&crash_path);

    let mut hub = Phase3ReviewHub {
        state_path: path.clone(),
        in_flight_snapshot: None,
        create_threads: Vec::new(),
        create_sides: Vec::new(),
        reconcile_calls: Vec::new(),
        reconcile_confirms: false,
        fail_next_side_subscribe: false,
        replies: VecDeque::new(),
    };

    // 1. Write-ahead persistence + escaped `//new` prompt across mid-request crash.
    let mut pane = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: None,
        reason: "dropped".into(),
    }));
    for ch in "//new".chars() {
        pane.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut hub,
        )
        .unwrap();
    }
    pane.handle_key(enter, &mut hub).unwrap();
    let sent_cmd = hub.create_threads[0].command_id.clone().unwrap();
    let sent_msg = hub.create_threads[0].client_message_id.clone().unwrap();
    std::fs::write(
        &crash_path,
        hub.in_flight_snapshot
            .as_deref()
            .expect("write-ahead state should be flushed before request"),
    )
    .unwrap();

    // Cold restart from mid-request crash snapshot blocks immediate Enter, restores `//new`,
    // and allows Alt+D dismissal AFTER Alt+R so later sends use fresh IDs.
    let mut crashed = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&crash_path),
    );
    crashed.sync_initial(&mut hub).unwrap();
    assert!(crashed.composer.text().is_empty());
    crashed.handle_paste("unrelated");
    crashed.handle_key(enter, &mut hub).unwrap();
    assert_eq!(
        hub.create_threads.len(),
        1,
        "mid-request crash must block blind Enter"
    );

    crashed.handle_key(clear, &mut hub).unwrap();
    crashed.handle_key(restore, &mut hub).unwrap();
    assert_eq!(crashed.composer.text(), "//new");

    crashed.handle_key(dismiss, &mut hub).unwrap();
    assert!(render_text(&mut crashed).contains("Warning dismissed"));
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "t-after-dismiss".into(),
    }));
    crashed.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.create_threads.len(), 2);
    assert_eq!(hub.create_threads[1].prompt, "/new");
    assert_ne!(
        hub.create_threads[1].command_id.as_deref(),
        Some(sent_cmd.as_str())
    );
    assert_ne!(
        hub.create_threads[1].client_message_id.as_deref(),
        Some(sent_msg.as_str())
    );

    // 2. Opening the pending Side chat and returning to + New preserves its reconciliation target;
    // reconciling while an unrelated new draft exists keeps that draft intact instead of switching.
    let mut side_pane = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    side_pane.apply_snapshot(snapshot("local"));
    side_pane.open_new_side_chat(&mut hub).unwrap();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: Some("fork-reconcile".into()),
        reason: "dispatch ack lost".into(),
    }));
    side_pane.handle_paste("already arrived");
    side_pane.handle_key(enter, &mut hub).unwrap();
    let side_msg_id = hub.create_sides[0].client_message_id.clone().unwrap();

    // Opening the uncertain fork then returning to + New must NOT erase target_thread_id.
    side_pane
        .select_side_chat(Some("fork-reconcile".into()), &mut hub)
        .unwrap();
    side_pane.open_new_side_chat(&mut hub).unwrap();
    side_pane.handle_paste("unrelated next side draft");

    hub.reconcile_confirms = true;
    side_pane.handle_key(restore, &mut hub).unwrap();
    assert_eq!(
        hub.reconcile_calls,
        vec![("fork-reconcile".into(), side_msg_id)]
    );
    assert_eq!(
        hub.create_sides.len(),
        1,
        "reconciled Side chat must not replay"
    );
    assert_eq!(
        side_pane.side_chat.composer.text(),
        "unrelated next side draft",
        "reconciling old delivery must not discard an unrelated draft"
    );
    assert!(side_pane.side_chat.new_mode);
    assert!(render_text(&mut side_pane).contains("Delivery confirmed"));

    // 2b. Write-ahead save failure (state path is an existing directory) aborts dispatch and
    // preserves editable drafts for both New chat and New Side chat.
    let dir_state = std::env::temp_dir().join(format!("penguins-bad-state-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir_state);
    let mut unsavable = ThreadPane::new_with_state(
        "pane-ro".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&dir_state),
    );
    unsavable.sync_initial(&mut hub).unwrap();
    let before_threads = hub.create_threads.len();
    unsavable.handle_paste("do not send if save fails");
    unsavable.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.create_threads.len(), before_threads);
    assert_eq!(unsavable.composer.text(), "do not send if save fails");
    assert!(render_text(&mut unsavable).contains("not sent"));

    unsavable.thread_id = Some("t1".into());
    unsavable.apply_snapshot(snapshot("local"));
    unsavable.open_new_side_chat(&mut hub).unwrap();
    let before_sides = hub.create_sides.len();
    unsavable.handle_paste("side do not send");
    unsavable.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.create_sides.len(), before_sides);
    assert_eq!(unsavable.side_chat.composer.text(), "side do not send");
    let _ = std::fs::remove_dir_all(&dir_state);

    // 2c. Pre-dispatch Error on retry preserves original IDs, and a stale second pane cannot
    // overwrite an unresolved write-ahead record.
    let race_path = std::env::temp_dir().join(format!("penguins-race-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&race_path);
    let mut pane_a = ThreadPane::new_with_state(
        "pane-a".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&race_path),
    );
    pane_a.sync_initial(&mut hub).unwrap();
    let mut pane_b = ThreadPane::new_with_state(
        "pane-b".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&race_path),
    );
    pane_b.sync_initial(&mut hub).unwrap();
    let count_before_a = hub.create_threads.len();
    hub.replies.push_back(Ok(HubResponse::CreateUnconfirmed {
        env_id: "local".into(),
        target_thread_id: None,
        reason: "lost ack".into(),
    }));
    pane_a.handle_paste("retry me");
    pane_a.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.create_threads.len(), count_before_a + 1);
    let a_cmd = hub.create_threads[count_before_a]
        .command_id
        .clone()
        .unwrap();
    let a_msg = hub.create_threads[count_before_a]
        .client_message_id
        .clone()
        .unwrap();

    // Stale pane_b must NOT overwrite pane_a's unresolved record or dispatch.
    pane_b.handle_paste("stale duplicate");
    pane_b.handle_key(enter, &mut hub).unwrap();
    assert_eq!(hub.create_threads.len(), count_before_a + 1);
    assert_eq!(pane_b.composer.text(), "stale duplicate");
    assert!(render_text(&mut pane_b).contains("Alt+R"));

    // Retry hitting pre-dispatch Error still preserves pane_a's original IDs on next Enter.
    pane_a.handle_key(restore, &mut hub).unwrap();
    hub.replies
        .push_back(Ok(HubResponse::Error("model discovery failed".into())));
    pane_a.handle_key(enter, &mut hub).unwrap();
    assert_eq!(pane_a.composer.text(), "retry me");
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "t-reused".into(),
    }));
    pane_a.handle_key(enter, &mut hub).unwrap();
    let last_req = hub.create_threads.last().unwrap();
    assert_eq!(last_req.command_id.as_deref(), Some(a_cmd.as_str()));
    assert_eq!(last_req.client_message_id.as_deref(), Some(a_msg.as_str()));
    let _ = std::fs::remove_file(&race_path);

    // 3. Failed subscribe_side_chat after CreatedThread does not resurrect the completed retry.
    side_pane.open_new_side_chat(&mut hub).unwrap();
    hub.fail_next_side_subscribe = true;
    hub.replies.push_back(Ok(HubResponse::CreatedThread {
        env_id: "local".into(),
        thread_id: "side-done".into(),
    }));
    side_pane.handle_paste("completed before sub fail");
    assert!(side_pane.handle_key(enter, &mut hub).is_err());

    let mut after_sub_fail = ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    after_sub_fail
        .switch_thread(
            "local".into(),
            Some("t1".into()),
            Some("p1".into()),
            &mut hub,
        )
        .unwrap();
    after_sub_fail.open_new_side_chat(&mut hub).unwrap();
    assert!(!render_text(&mut after_sub_fail).contains("Alt+R"));

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&crash_path);
}
