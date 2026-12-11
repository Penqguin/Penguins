use penguins::clipboard::LocalClipboard;
use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::protocol::{
    ActivityEntry, ActivityEntryKind, AttentionState, BranchInfo, CreateThreadSpec,
    EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest, HubResponse,
    InteractionMode, ModelCatalogEntry, ModelSelection, RequestDispatchResult, RequestResponse,
    RuntimeMode, ThreadAttention, ThreadCommand, ThreadMeta, ThreadSnapshotData, TranscriptMessage,
};
use penguins::requests::{Choice, Decision, Question, Request, RequestSnapshot, RequestState};
use penguins::skills::Skill;
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::{PaneFocus, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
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

struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

impl LocalClipboard for RecordingClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

struct FakeHubClient {
    requests: Vec<HubRequest>,
    responses: VecDeque<HubResponse>,
    events: VecDeque<HubEvent>,
    initial_thread: Option<ThreadSnapshotData>,
}

impl FakeHubClient {
    fn new(initial_thread: Option<ThreadSnapshotData>) -> Self {
        Self {
            requests: Vec::new(),
            responses: VecDeque::new(),
            events: VecDeque::new(),
            initial_thread,
        }
    }
}

impl HubClient for FakeHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        if let Some(resp) = self.responses.pop_front() {
            return Ok(resp);
        }
        match req {
            HubRequest::SubscribeThread { .. } => {
                Ok(HubResponse::Thread(self.initial_thread.clone()))
            }
            HubRequest::ListModels { .. } => Ok(HubResponse::Models(Vec::new())),
            HubRequest::ListProjects { .. } => Ok(HubResponse::Projects(Vec::new())),
            HubRequest::ListBranches { .. } => Ok(HubResponse::Branches(Vec::new())),
            HubRequest::CheckShellJobs { .. } => Ok(HubResponse::ShellJobs(Vec::new())),
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(self.events.pop_front())
    }
}

fn sample_snapshot(
    messages: Vec<TranscriptMessage>,
    attention: ThreadAttention,
) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: "Alt-screen TUI".into(),
            status: "completed".into(),
            active_run_id: None,
            parent_thread_id: None,
            worktree_path: Some("/tmp/wt".into()),
            branch: Some("feat/tui".into()),
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            updated_at: None,
        },
        project_root: "/tmp/proj".into(),
        messages,
        activity: vec![ActivityEntry {
            id: "act-1".into(),
            run_id: "r1".into(),
            ordinal: 1,
            status: "completed".into(),
            kind: ActivityEntryKind::Command {
                command: "cargo test".into(),
                exit_code: Some(0),
                output_preview: Some("test result: ok. 12 passed".into()),
            },
        }],
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention,
    }
}

#[test]
fn thread_pane_reports_focus_at_bottom_for_done_unread_and_shows_new_messages_badge_when_scrolled_up()
 {
    let mut messages = Vec::new();
    for i in 0..30 {
        messages.push(TranscriptMessage {
            id: format!("m{i}"),
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: format!("Message line {i} with enough content to fill rows."),
            run_id: Some("r1".into()),
            streaming: false,
        });
    }
    let snap = sample_snapshot(
        messages.clone(),
        ThreadAttention {
            state: AttentionState::DoneUnread,
            ..Default::default()
        },
    );
    let mut client = FakeHubClient::new(Some(snap.clone()));
    let mut pane = ThreadPane::new(
        "pane-1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.sync_initial(&mut client).unwrap();

    // Sync at bottom should report ReportFocusAtBottom to clear DoneUnread.
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::ReportFocusAtBottom { thread_id, .. })
        if thread_id == "t1"
    )));

    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();

    // Scroll up via mouse wheel.
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    )
    .unwrap();
    assert!(pane.scroll_from_bottom > 0);

    // Incoming message while scrolled up triggers `↓ New messages` badge.
    let mut updated = snap;
    updated.messages.push(TranscriptMessage {
        id: "m_new".into(),
        role: "assistant".into(),
        text: "Fresh reply arrived!".into(),
        run_id: Some("r2".into()),
        streaming: false,
    });
    pane.apply_hub_event(HubEvent::ThreadUpdated(updated), &mut client)
        .unwrap();
    assert!(pane.has_new_messages);

    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("↓ New messages"), "{screen}");

    // Jump to bottom via Transcript focus `G` clears badge and resets scroll.
    pane.focus = PaneFocus::Transcript;
    pane.handle_key(key(KeyCode::Char('G')), &mut client)
        .unwrap();
    assert_eq!(pane.scroll_from_bottom, 0);
    assert!(!pane.has_new_messages);
}

#[test]
fn thread_pane_expands_activity_and_copies_reply_and_code_block_with_osc52() {
    let snap = sample_snapshot(
        vec![
            TranscriptMessage {
                id: "m1".into(),
                role: "user".into(),
                text: "Run tests".into(),
                run_id: Some("r1".into()),
                streaming: false,
            },
            TranscriptMessage {
                id: "m2".into(),
                role: "assistant".into(),
                text: "Done:\n```rust\nfn answer() -> u32 { 42 }\n```".into(),
                run_id: Some("r1".into()),
                streaming: false,
            },
        ],
        ThreadAttention::default(),
    );
    let mut client = FakeHubClient::new(Some(snap));
    let mut pane = ThreadPane::new(
        "pane-1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    let local_copied = Arc::new(Mutex::new(Vec::new()));
    let osc_sink = Arc::new(Mutex::new(Vec::new()));
    pane.set_clipboard_sink(
        Box::new(RecordingClipboard(Arc::clone(&local_copied))),
        Arc::clone(&osc_sink),
        true,
    );
    pane.sync_initial(&mut client).unwrap();

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let before = buffer_text(&terminal);
    assert!(before.contains("▸ Ran cargo test"), "{before}");
    assert!(!before.contains("test result: ok. 12 passed"), "{before}");

    // Focus transcript, select activity item (index 1: user=0, activity=1, assistant=2), press Enter to expand.
    pane.focus = PaneFocus::Transcript;
    pane.focused_item_idx = Some(1);
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let after_expand = buffer_text(&terminal);
    assert!(after_expand.contains("▾ Ran cargo test"), "{after_expand}");
    assert!(
        after_expand.contains("test result: ok. 12 passed"),
        "{after_expand}"
    );

    // Select assistant message and press `Y` to copy code block via OSC 52 + tmux DCS passthrough.
    pane.focused_item_idx = Some(2);
    pane.handle_key(key(KeyCode::Char('Y')), &mut client)
        .unwrap();
    assert_eq!(
        *local_copied.lock().unwrap(),
        vec!["fn answer() -> u32 { 42 }".to_owned()]
    );
    let osc_str = String::from_utf8(osc_sink.lock().unwrap().clone()).unwrap();
    assert!(osc_str.starts_with("\x1bPtmux;\x1b\x1b]52;c;"));
    assert!(pane.toast().unwrap().contains("Copied code block"));

    // Press `y` in Composer via Ctrl+Y to copy last assistant reply.
    pane.focus = PaneFocus::Composer;
    pane.handle_key(
        key_mod(KeyCode::Char('y'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    assert_eq!(local_copied.lock().unwrap().len(), 2);
    assert!(pane.toast().unwrap().contains("Copied assistant reply"));
}

#[test]
fn inline_request_card_defers_with_esc_preserving_draft_and_rechecks_on_submit() {
    let mut snap = sample_snapshot(Vec::new(), ThreadAttention::default());
    snap.pending_requests = vec![Request::ApprovalRequest {
        id: "req-1".into(),
        kind: "command".into(),
        prompt: Some("Allow rm -rf build?".into()),
        reason: None,
        options: Some(vec![
            Decision {
                decision: "accept".into(),
                label: "Approve once".into(),
                warning: None,
            },
            Decision {
                decision: "decline".into(),
                label: "Decline".into(),
                warning: None,
            },
        ]),
    }];
    snap.attention.state = AttentionState::Blocked;

    let mut client = FakeHubClient::new(Some(snap));
    let mut pane = ThreadPane::new(
        "pane-1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.composer.set_draft("keep my draft intact");
    pane.sync_initial(&mut client).unwrap();

    assert!(pane.request_card.is_some());
    assert_eq!(pane.focus, PaneFocus::RequestCard);

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("Approval required"), "{screen}");
    assert!(screen.contains("Allow rm -rf build?"), "{screen}");

    // Esc defers request and restores Composer focus with Draft intact.
    pane.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(pane.request_card.is_none());
    assert_eq!(pane.focus, PaneFocus::Composer);
    assert_eq!(pane.composer.text(), "keep my draft intact");
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::DeferRequest { request_id, .. })
        if request_id == "req-1"
    )));

    // Reopen via `/requests` without losing draft (using Command Palette or slash command).
    let saved = pane.composer.text();
    pane.composer.set_draft("/requests");
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(pane.request_card.is_some());
    assert_eq!(pane.focus, PaneFocus::RequestCard);
    pane.composer.set_draft(&saved);

    // If Hub reports CheckFailed, pane keeps Retry card open.
    client.responses.push_back(HubResponse::RequestOutcome(
        RequestDispatchResult::CheckFailed {
            reason: "snapshot timeout".into(),
        },
    ));
    pane.handle_key(key(KeyCode::Char('1')), &mut client)
        .unwrap();
    assert!(pane.request_card.is_some());
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let retry_screen = buffer_text(&terminal);
    assert!(retry_screen.contains("Retry Response"), "{retry_screen}");

    // Retry succeeds -> Accepted clears card and restores Draft!
    client
        .responses
        .push_back(HubResponse::RequestOutcome(RequestDispatchResult::Accepted));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(pane.request_card.is_none());
    assert_eq!(pane.focus, PaneFocus::Composer);
    assert_eq!(pane.composer.text(), "keep my draft intact");
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            request_id,
            response: RequestResponse::Decision { decision },
            ..
        }) if request_id == "req-1" && decision == "accept"
    )));
}

#[test]
fn multi_question_request_card_and_archive_modal_checkbox_default_unchecked() {
    let mut snap = sample_snapshot(Vec::new(), ThreadAttention::default());
    snap.pending_requests = vec![Request::UserInputRequest {
        id: "q-req".into(),
        questions: vec![Question {
            id: "q1".into(),
            header: "Target".into(),
            question: "Pick target".into(),
            options: vec![Choice {
                label: "Local".into(),
                description: "Local server".into(),
                value: Some("local".into()),
            }],
            initial_answer: None,
            multi_select: false,
            allow_custom_answer: Some(false),
            required: Some(true),
        }],
    }];
    let mut client = FakeHubClient::new(Some(snap));
    let mut pane = ThreadPane::new(
        "pane-1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.sync_initial(&mut client).unwrap();

    client
        .responses
        .push_back(HubResponse::RequestOutcome(RequestDispatchResult::Accepted));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            request_id,
            response: RequestResponse::Answers { answers },
            ..
        }) if request_id == "q-req" && answers.get("q1") == Some(&json!("local"))
    )));

    // Open Command Palette -> Archive or delete thread, verifying running jobs warning + unchecked checkbox.
    pane.handle_key(
        key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    for ch in "archive".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    client
        .responses
        .push_back(HubResponse::ShellJobs(vec!["cargo watch".into()]));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let modal_screen = buffer_text(&terminal);
    assert!(modal_screen.contains("cargo watch"), "{modal_screen}");
    assert!(
        modal_screen.contains("[ ] Remove clean git worktree"),
        "{modal_screen}"
    );

    // Confirm without toggling checkbox -> remove_clean_worktree == false!
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::ArchiveThread {
            thread_id,
            remove_clean_worktree: false,
            ..
        }) if thread_id == "t1"
    )));
}

struct FakeEnvironment {
    threads: BTreeMap<String, ThreadSnapshotData>,
    request_state: RequestState,
}

impl Environment for FakeEnvironment {
    fn id(&self) -> &str {
        "local"
    }

    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        Ok(ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p1".into(),
                title: "Penguins".into(),
                workspace_root: "/tmp/proj".into(),
                archived: false,
            }],
            threads: self
                .threads
                .values()
                .map(|s| ThreadShellRecord {
                    meta: s.meta.clone(),
                    pending_request_ids: s
                        .pending_requests
                        .iter()
                        .map(|r| r.id().to_owned())
                        .collect(),
                    queued_count: s.queued_messages.len(),
                    last_run_failed: false,
                })
                .collect(),
            workflows: Vec::new(),
        })
    }

    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.threads
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable("missing thread".into()))
    }

    fn pending_requests_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        let snap = self.fetch_thread(thread_id)?;
        let mut states = BTreeMap::new();
        for req in &snap.pending_requests {
            states.insert(req.id().to_owned(), self.request_state);
        }
        Ok(RequestSnapshot {
            requests: snap.pending_requests,
            states,
        })
    }

    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(Vec::new())
    }

    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        Ok(Vec::new())
    }

    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(Vec::new())
    }

    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "p2".into(),
            title: "Added".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }

    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let mut snap = sample_snapshot(
            vec![TranscriptMessage {
                id: "u1".into(),
                role: "user".into(),
                text: spec.prompt.clone(),
                run_id: None,
                streaming: false,
            }],
            ThreadAttention::default(),
        );
        snap.meta.thread_id = "t-created".into();
        self.threads.insert("t-created".into(), snap);
        Ok("t-created".into())
    }

    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        if let Some(snap) = self.threads.get_mut(thread_id) {
            snap.messages.push(TranscriptMessage {
                id: "m-sent".into(),
                role: "user".into(),
                text: text.into(),
                run_id: None,
                streaming: false,
            });
        }
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: Some("run-1".into()),
            queued: false,
        })
    }

    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn respond_request(
        &mut self,
        thread_id: &str,
        request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        if let Some(snap) = self.threads.get_mut(thread_id) {
            snap.pending_requests.retain(|r| r.id() != request_id);
        }
        Ok(())
    }

    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn delete_thread(
        &mut self,
        _thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn unsubscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(Vec::new())
    }
}

#[test]
fn standalone_client_supports_ctrl_t_thread_switching_and_draft_preservation() {
    let mut threads = BTreeMap::new();
    let s1 = sample_snapshot(
        vec![TranscriptMessage {
            id: "m1".into(),
            role: "assistant".into(),
            text: "Hello from thread 1".into(),
            run_id: None,
            streaming: false,
        }],
        ThreadAttention::default(),
    );
    let mut s2 = sample_snapshot(
        vec![TranscriptMessage {
            id: "m2".into(),
            role: "assistant".into(),
            text: "Hello from thread 2".into(),
            run_id: None,
            streaming: false,
        }],
        ThreadAttention::default(),
    );
    s2.meta.thread_id = "t2".into();
    s2.meta.title = "Second Thread".into();
    threads.insert("t1".into(), s1);
    threads.insert("t2".into(), s2);

    let env = FakeEnvironment {
        threads,
        request_state: RequestState::Ready,
    };
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut pane = ThreadPane::new(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.standalone_mode = true;
    pane.sync_initial(&mut client).unwrap();
    pane.composer.set_draft("draft in t1");

    // Open Ctrl+T thread picker, filter to Second Thread, press Enter -> switches to t2.
    pane.handle_key(
        key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    for ch in "Second".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));
    assert_eq!(pane.composer.text(), "");

    // Switch back to t1 via Ctrl+T -> draft in t1 is restored!
    pane.handle_key(
        key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    for ch in "Alt-screen".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert_eq!(pane.thread_id.as_deref(), Some("t1"));
    assert_eq!(pane.composer.text(), "draft in t1");
}

#[test]
fn new_command_detaches_from_active_thread_and_mode_pills_toggle_once() {
    let snap = sample_snapshot(
        vec![TranscriptMessage {
            id: "m1".into(),
            role: "assistant".into(),
            text: "Existing thread reply".into(),
            run_id: None,
            streaming: false,
        }],
        ThreadAttention::default(),
    );
    let mut client = FakeHubClient::new(Some(snap.clone()));
    client
        .responses
        .push_back(HubResponse::Thread(Some(snap.clone())));
    client
        .responses
        .push_back(HubResponse::Models(vec![ModelCatalogEntry {
            instance_id: "codex".into(),
            provider_name: "Codex".into(),
            slug: "gpt-6.2-sol".into(),
            display_name: "GPT-6.2 Sol".into(),
            options: Vec::new(),
        }]));
    client
        .responses
        .push_back(HubResponse::Projects(Vec::new()));

    let mut pane = ThreadPane::new(
        "browse".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.sync_initial(&mut client).unwrap();
    assert_eq!(pane.thread_id.as_deref(), Some("t1"));

    // Type `/new` and press Enter while viewing active thread `t1`.
    for ch in "/new".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(pane.composer.new_thread_mode);
    assert_eq!(pane.thread_id, None);
    assert!(pane.snapshot.is_none());
    // Default model resolved from catalog when active thread had `model: None`.
    assert_eq!(
        pane.composer
            .new_options
            .model
            .as_ref()
            .map(|m| m.model.as_str()),
        Some("gpt-6.2-sol")
    );

    // An incoming ThreadUpdated for the old thread `t1` must NOT hijack `/new` mode.
    pane.apply_hub_event(HubEvent::ThreadUpdated(snap), &mut client)
        .unwrap();
    assert!(pane.composer.new_thread_mode);
    assert!(pane.snapshot.is_none());

    // Pressing Alt+r and Alt+i in `/new` mode must toggle exactly ONCE (never double-toggle).
    assert_eq!(
        pane.composer.new_options.runtime_mode,
        RuntimeMode::FullAccess
    );
    assert_eq!(
        pane.composer.new_options.interaction_mode,
        InteractionMode::Default
    );
    pane.handle_key(key_mod(KeyCode::Char('r'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert_eq!(
        pane.composer.new_options.runtime_mode,
        RuntimeMode::ApprovalRequired
    );
    pane.handle_key(key_mod(KeyCode::Char('i'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert_eq!(
        pane.composer.new_options.interaction_mode,
        InteractionMode::Plan
    );

    // Focus pill bar (BackTab), move to Runtime pill (index 2), press Space -> advances ONCE.
    pane.handle_key(key(KeyCode::BackTab), &mut client).unwrap();
    pane.handle_key(key(KeyCode::Right), &mut client).unwrap();
    pane.handle_key(key(KeyCode::Right), &mut client).unwrap();
    pane.handle_key(key(KeyCode::Char(' ')), &mut client)
        .unwrap();
    assert_eq!(
        pane.composer.new_options.runtime_mode,
        RuntimeMode::AutoAcceptEdits
    );
    // Move to Interaction pill (index 3), press Enter -> toggles ONCE back to Default.
    pane.handle_key(key(KeyCode::Right), &mut client).unwrap();
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert_eq!(
        pane.composer.new_options.interaction_mode,
        InteractionMode::Default
    );
}

#[test]
fn archive_delete_blocks_when_shell_job_inspection_fails() {
    let snap = sample_snapshot(Vec::new(), ThreadAttention::default());
    let mut client = FakeHubClient::new(Some(snap.clone()));
    let mut pane = ThreadPane::new(
        "browse".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.sync_initial(&mut client).unwrap();

    // Open command palette (Ctrl+P), filter to Archive, and inject a CheckShellJobs error.
    pane.handle_key(
        key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    for ch in "Archive".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    client
        .responses
        .push_back(HubResponse::Error("tmux list-panes failed".into()));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();

    // Modal must NOT open when shell job inspection fails, and toast surfaces the error.
    assert!(pane.modal.is_none());
    let toast = pane.toast().unwrap_or_default();
    assert!(
        toast.contains("tmux list-panes failed"),
        "toast was: {toast}"
    );
}

#[test]
fn archive_confirmation_surfaces_hub_error_and_disconnected_send_preserves_draft() {
    struct DisconnectingClient {
        inner: FakeHubClient,
        fail_next_send: bool,
    }
    impl HubClient for DisconnectingClient {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            if self.fail_next_send
                && matches!(
                    req,
                    HubRequest::ThreadCommand(ThreadCommand::SendMessage { .. })
                )
            {
                self.fail_next_send = false;
                return Err("Penguins Hub disconnected.".into());
            }
            self.inner.request(req)
        }
        fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
            self.inner.poll_event(timeout)
        }
    }

    let snap = sample_snapshot(Vec::new(), ThreadAttention::default());
    let mut client = DisconnectingClient {
        inner: FakeHubClient::new(Some(snap.clone())),
        fail_next_send: true,
    };
    let mut pane = ThreadPane::new(
        "browse".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
    );
    pane.sync_initial(&mut client).unwrap();

    // 1. Disconnected send preserves the exact raw editor text (including escaped `//new`) so
    //    retrying Enter sends `"/new"` as a prompt instead of triggering `/new` command mode.
    for ch in "//new".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert_eq!(pane.composer.text(), "//new");
    assert!(!pane.composer.new_thread_mode);
    assert!(
        pane.toast().unwrap_or_default().contains("draft preserved"),
        "toast was: {:?}",
        pane.toast()
    );
    // Retrying Enter now succeeds and dispatches `"/new"` as a normal SendMessage prompt.
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(!pane.composer.new_thread_mode);
    assert!(client.inner.requests.iter().any(|r| matches!(
        r,
        HubRequest::ThreadCommand(ThreadCommand::SendMessage { text, .. }) if text == "/new"
    )));

    // 2. Archive confirmation returning HubResponse::Error must NOT show "Archived thread".
    pane.handle_key(
        key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &mut client,
    )
    .unwrap();
    for ch in "Archive".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    client
        .inner
        .responses
        .push_back(HubResponse::ShellJobs(Vec::new()));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(pane.modal.is_some());

    client.inner.responses.push_back(HubResponse::Error(
        "Active Companion shell jobs changed (cargo); reopen archive/delete to confirm.".into(),
    ));
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    let toast = pane.toast().unwrap_or_default();
    assert!(
        toast.contains("Active Companion shell jobs changed"),
        "expected Hub error toast, got: {toast}"
    );
    assert!(!toast.contains("Archived thread"));
}
