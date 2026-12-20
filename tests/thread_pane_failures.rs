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
