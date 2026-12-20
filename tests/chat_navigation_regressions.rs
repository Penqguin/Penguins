use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{
    ActivityEntry, ActivityEntryKind, AttentionState, BranchInfo, CreateSideChatSpec,
    CreateThreadSpec, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest,
    HubResponse, InteractionMode, ModelCatalogEntry, ModelOptionDef, ModelSelection,
    RequestResponse, RuntimeMode, ThreadAttention, ThreadCommand, ThreadLineage, ThreadMeta,
    ThreadSnapshotData, TranscriptMessage,
};
use penguins::requests::{Decision, Request, RequestSnapshot};
use penguins::skills::Skill;
use penguins::state::{ProjectDefaults, WorkspaceState};
use penguins::tui::modals::{
    CommandPaletteModal, HelpModal, Modal, ModalOutcome, ModalResult, WorktreePickerModal,
};
use penguins::tui::tree::TreeModal;
use penguins::tui::{StandaloneHubClient, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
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

fn temp_state_path(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "penguins-reg-{label}-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn make_meta(
    env_id: &str,
    thread_id: &str,
    project_id: &str,
    title: &str,
    lineage: ThreadLineage,
) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: lineage.parent_thread_id.clone(),
        lineage,
        worktree_path: None,
        branch: Some("main".into()),
        model: Some(ModelSelection {
            instance_id: "codex".into(),
            model: "gpt-6-luna".into(),
            options: BTreeMap::from([("reasoningEffort".into(), "medium".into())]),
        }),
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: Some("2026-12-19T00:00:00.000Z".into()),
    }
}

fn make_snapshot(meta: ThreadMeta, text: &str, state: AttentionState) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta,
        project_root: "/tmp/proj".into(),
        messages: vec![TranscriptMessage {
            id: "m1".into(),
            role: "assistant".into(),
            text: text.into(),
            run_id: None,
            streaming: false,
        }],
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention {
            state,
            ..ThreadAttention::default()
        },
    }
}

fn side_lineage(parent: &str) -> ThreadLineage {
    ThreadLineage {
        parent_thread_id: Some(parent.into()),
        root_thread_id: Some(parent.into()),
        relationship_to_parent: Some("fork".into()),
        side_chat: true,
        workflow_step: false,
        creation_source: Some("web".into()),
    }
}

fn subagent_lineage(parent: &str) -> ThreadLineage {
    ThreadLineage {
        parent_thread_id: Some(parent.into()),
        root_thread_id: Some(parent.into()),
        relationship_to_parent: Some("subagent".into()),
        side_chat: false,
        workflow_step: false,
        creation_source: Some("provider".into()),
    }
}

fn sample_models() -> Vec<ModelCatalogEntry> {
    vec![ModelCatalogEntry {
        instance_id: "codex".into(),
        provider_name: "Codex".into(),
        slug: "gpt-6-luna".into(),
        display_name: "GPT-6 Luna".into(),
        options: vec![ModelOptionDef {
            id: "reasoningEffort".into(),
            label: "Reasoning".into(),
            values: vec!["low".into(), "medium".into(), "high".into()],
            default: Some("medium".into()),
        }],
    }]
}

#[derive(Default)]
struct RegEnvState {
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: HashMap<String, ThreadSnapshotData>,
    branches_by_project: HashMap<String, Vec<BranchInfo>>,
    unsubscribed: Vec<String>,
    events: VecDeque<EnvEvent>,
    fail_side_delivery_once: bool,
    side_calls: Vec<CreateSideChatSpec>,
    sent_messages: Vec<(String, String)>,
    interrupted: Vec<String>,
    runtime_changes: Vec<(String, RuntimeMode)>,
    interaction_changes: Vec<(String, InteractionMode)>,
    model_changes: Vec<(String, ModelSelection)>,
}

struct RegEnv {
    id: String,
    state: Arc<Mutex<RegEnvState>>,
}

impl Environment for RegEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        let st = self.state.lock().unwrap();
        Ok(ShellSnapshot {
            projects: st.projects.clone(),
            threads: st.threads.clone(),
            workflows: Vec::new(),
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .snapshots
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable(format!("missing {thread_id}")))
    }
    fn pending_requests_snapshot(
        &mut self,
        _thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(sample_models())
    }
    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn list_branches(&mut self, project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .branches_by_project
            .get(project_id)
            .cloned()
            .unwrap_or_default())
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "added".into(),
            title: "Added".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }
    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let mut st = self.state.lock().unwrap();
        let tid = format!("created-{}", st.threads.len() + 1);
        let meta = make_meta(
            &self.id,
            &tid,
            &spec.project_id,
            "Created",
            ThreadLineage::default(),
        );
        st.threads.push(ThreadShellRecord {
            meta: meta.clone(),
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        });
        st.snapshots.insert(
            tid.clone(),
            make_snapshot(meta, &spec.prompt, AttentionState::Idle),
        );
        Ok(tid)
    }
    fn create_side_chat(&mut self, spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        let mut st = self.state.lock().unwrap();
        st.side_calls.push(spec.clone());
        let tid = spec
            .target_thread_id
            .clone()
            .unwrap_or_else(|| "forked-target-1".into());
        if st.fail_side_delivery_once {
            st.fail_side_delivery_once = false;
            return Err(EnvironmentError::SideChatPending {
                target_thread_id: tid,
                reason: "temporary delivery error".into(),
            });
        }
        let meta = make_meta(
            &self.id,
            &tid,
            &spec.project_id,
            "Side chat",
            side_lineage(&spec.parent_thread_id),
        );
        st.threads.push(ThreadShellRecord {
            meta: meta.clone(),
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        });
        st.snapshots.insert(
            tid.clone(),
            make_snapshot(meta, &spec.prompt, AttentionState::Idle),
        );
        Ok(tid)
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .sent_messages
            .push((thread_id.into(), text.into()));
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: None,
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .interrupted
            .push(thread_id.into());
        Ok(())
    }
    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(
        &mut self,
        thread_id: &str,
        model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .model_changes
            .push((thread_id.into(), model.clone()));
        Ok(())
    }
    fn set_runtime_mode(
        &mut self,
        thread_id: &str,
        mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .runtime_changes
            .push((thread_id.into(), mode));
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        thread_id: &str,
        mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .interaction_changes
            .push((thread_id.into(), mode));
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
    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .unsubscribed
            .push(thread_id.into());
        Ok(())
    }
    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(self.state.lock().unwrap().events.drain(..).collect())
    }
}

#[test]
fn state_locked_merge_preserves_concurrent_keys_and_uses_private_mode() {
    let path = temp_state_path("merge");
    let mut a = WorkspaceState::for_path(&path);
    let mut b = WorkspaceState::for_path(&path);

    a.set_draft(WorkspaceState::draft_thread_key("local", "t1"), "draft A");
    a.set_thread_scroll("local", "t1", 7);
    a.save_default().unwrap();

    b.set_draft(WorkspaceState::draft_thread_key("local", "t2"), "draft B");
    b.set_side_scroll("local", "t1", "s1", 4);
    b.set_project_defaults(
        "local",
        "proj",
        ProjectDefaults {
            branch: Some("main".into()),
            ..ProjectDefaults::default()
        },
    );
    b.save_default().unwrap();

    let reloaded = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(
        reloaded.get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        "draft A"
    );
    assert_eq!(
        reloaded.get_draft(&WorkspaceState::draft_thread_key("local", "t2")),
        "draft B"
    );
    let prefs = reloaded.get_thread_prefs("local", "t1").unwrap();
    assert_eq!(prefs.scroll_from_bottom, 7);
    assert_eq!(prefs.side_scroll_by_id.get("s1"), Some(&4));
    assert_eq!(
        reloaded
            .get_project_defaults("local", "proj")
            .and_then(|d| d.branch.as_deref()),
        Some("main")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_ne!(
        WorkspaceState::scoped_window_key(Some("sock-a"), "penguins", "@1"),
        WorkspaceState::scoped_window_key(Some("sock-b"), "penguins", "@1")
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn existing_and_none_project_drafts_restore_and_clear_on_send() {
    let path = temp_state_path("drafts");
    let mut seed = WorkspaceState::for_path(&path);
    seed.set_draft(
        WorkspaceState::draft_thread_key("local", "t1"),
        "restored draft",
    );
    seed.set_draft(WorkspaceState::draft_new_key("local", None), "new fallback");
    seed.save_default().unwrap();

    let env_state = Arc::new(Mutex::new(RegEnvState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        snapshots: HashMap::from([(
            "t1".into(),
            make_snapshot(
                make_meta("local", "t1", "proj", "T1", ThreadLineage::default()),
                "hi",
                AttentionState::Idle,
            ),
        )]),
        ..RegEnvState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(RegEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));

    // Existing thread draft restores on startup and clears on send.
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    assert_eq!(pane.composer.text(), "restored draft");
    pane.sync_initial(&mut client).unwrap();
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    let after = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(
        after.get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        ""
    );

    // None-project fallback new chat draft clears on first send.
    let mut new_pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        None,
        None,
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    assert_eq!(
        new_pane.composer.text(),
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_key("local", None))
    );
    new_pane.sync_initial(&mut client).unwrap();
    new_pane
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    let after2 = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(
        after2.get_draft(&WorkspaceState::draft_new_key("local", None)),
        ""
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn hub_delivers_live_sidebar_updates_to_thread_panes_and_releases_dead_side_subscriptions() {
    let p_meta = make_meta("local", "p1", "proj", "Parent", ThreadLineage::default());
    let s1_meta = make_meta("local", "s1", "proj", "Side 1", side_lineage("p1"));
    let s2_meta = make_meta("local", "s2", "proj", "Side 2", side_lineage("p1"));
    let env_state = Arc::new(Mutex::new(RegEnvState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s2_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: HashMap::from([
            (
                "p1".into(),
                make_snapshot(p_meta, "p", AttentionState::Idle),
            ),
            (
                "s1".into(),
                make_snapshot(s1_meta, "s1", AttentionState::Idle),
            ),
            (
                "s2".into(),
                make_snapshot(s2_meta, "s2", AttentionState::Idle),
            ),
        ]),
        ..RegEnvState::default()
    }));
    let sock = std::env::temp_dir().join(format!("penguins-reg-hub-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let server = Arc::new(
        HubServer::new(
            &sock,
            vec![Box::new(RegEnv {
                id: "local".into(),
                state: Arc::clone(&env_state),
            })],
        )
        .with_state_path(None),
    );
    let srv = Arc::clone(&server);
    let handle = thread::spawn(move || srv.run());
    for _ in 0..40 {
        if let Ok(mut c) = UnixSocketHubClient::connect(&sock)
            && matches!(c.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    let mut pane_client = UnixSocketHubClient::connect(&sock).unwrap();
    pane_client
        .request(HubRequest::SubscribeThread {
            pane_id: "pane-a".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();
    pane_client
        .request(HubRequest::SubscribeSideChat {
            pane_id: "pane-a".into(),
            env_id: "local".into(),
            thread_id: Some("s1".into()),
        })
        .unwrap();
    // Switching side chat releases previous `s1`.
    pane_client
        .request(HubRequest::SubscribeSideChat {
            pane_id: "pane-a".into(),
            env_id: "local".into(),
            thread_id: Some("s2".into()),
        })
        .unwrap();
    assert!(
        env_state
            .lock()
            .unwrap()
            .unsubscribed
            .contains(&"s1".into())
    );

    // ThreadPane receives live SidebarUpdated events!
    pane_client
        .request(HubRequest::ThreadCommand(ThreadCommand::DeferRequest {
            env_id: "local".into(),
            thread_id: "p1".into(),
            request_id: "r1".into(),
        }))
        .unwrap();
    let mut saw_sidebar_update = false;
    while let Ok(Some(ev)) = pane_client.poll_event(Duration::from_millis(120)) {
        if matches!(ev, HubEvent::SidebarUpdated(_)) {
            saw_sidebar_update = true;
            break;
        }
    }
    assert!(
        saw_sidebar_update,
        "ThreadPane must receive live SidebarUpdated"
    );

    // Dropping the pane client releases its side subscription `s2` too.
    drop(pane_client);
    for _ in 0..30 {
        if env_state
            .lock()
            .unwrap()
            .unsubscribed
            .contains(&"s2".into())
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        env_state
            .lock()
            .unwrap()
            .unsubscribed
            .contains(&"s2".into())
    );

    server.shutdown();
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn side_chat_retry_subagent_filtering_actions_and_focus_stability() {
    let mut parent_meta = make_meta("local", "p1", "proj", "Parent", ThreadLineage::default());
    parent_meta.active_run_id = None;
    let mut side_meta = make_meta("local", "s1", "proj", "Side", side_lineage("p1"));
    side_meta.active_run_id = Some("run-side".into());
    let sub_meta = make_meta("local", "sub1", "proj", "Sub", subagent_lineage("p1"));

    let mut side_snap = make_snapshot(side_meta.clone(), "side body", AttentionState::DoneUnread);
    side_snap.activity.push(ActivityEntry {
        id: "act-1".into(),
        run_id: "run-side".into(),
        ordinal: 1,
        status: "done".into(),
        kind: ActivityEntryKind::Command {
            command: "echo hi".into(),
            exit_code: Some(0),
            output_preview: Some("expanded-output-line".into()),
        },
    });
    let mut parent_snap = make_snapshot(parent_meta.clone(), "parent", AttentionState::Idle);
    parent_snap.pending_requests.push(Request::ApprovalRequest {
        id: "req-parent".into(),
        kind: "command".into(),
        prompt: Some("Approve?".into()),
        reason: None,
        options: Some(vec![Decision {
            decision: "accept".into(),
            label: "Accept".into(),
            warning: None,
        }]),
    });

    let env_state = Arc::new(Mutex::new(RegEnvState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: parent_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: side_meta,
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: HashMap::from([
            (
                "p1".into(),
                make_snapshot(parent_meta, "parent", AttentionState::Idle),
            ),
            ("s1".into(), side_snap),
        ]),
        fail_side_delivery_once: true,
        ..RegEnvState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(RegEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();

    // Subagent update must NOT enter side_chat state.
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snapshot(
            sub_meta,
            "sub msg",
            AttentionState::DoneUnread,
        )),
        &mut client,
    )
    .unwrap();
    assert!(!pane.side_chat.unread_ids.contains("sub1"));

    // Open side chat on `s1`, verify side /stop targets `s1` (NOT parent) and ReportFocusAtBottom runs.
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();
    assert!(pane.side_chat.focused);

    // Incoming parent pending request MUST NOT steal focus away from focused side chat!
    pane.apply_hub_event(HubEvent::ThreadUpdated(parent_snap), &mut client)
        .unwrap();
    assert!(pane.side_chat.focused);
    assert_ne!(pane.focus, penguins::tui::PaneFocus::RequestCard);

    // Side chat `/stop` interrupts `s1`!
    for ch in "/stop".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(env_state.lock().unwrap().interrupted, vec!["s1"]);

    // Side chat activity expansion renders details when clicked.
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(!buffer_text(&term).contains("expanded-output-line"));
    let act_rect = pane.side_chat.activity_hitboxes[0].0;
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: act_rect.x,
            row: act_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    )
    .unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("expanded-output-line"));

    // New side chat delivery failure retains target_thread_id & draft, and retry reuses SAME target.
    pane.open_new_side_chat(&mut client).unwrap();
    pane.side_chat.composer.set_draft("retry me");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(pane.side_chat.composer.text(), "retry me");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    let calls = env_state.lock().unwrap().side_calls.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].target_thread_id, None);
    assert_eq!(
        calls[1].target_thread_id.as_deref(),
        Some("forked-target-1")
    );
}

#[test]
fn shortcuts_overrides_tree_mouse_bleed_branch_picker_and_narrow_overlays() {
    // 1. Custom shortcut overrides remove hardcoded Ctrl+F bypass and render in Help/Palette.
    let cfg: Config = toml::from_str(
        r#"
narrow_sidebar_cols = 100
narrow_side_chat_cols = 100
side_chat_width = 44
[shortcuts]
sidebar = "Alt+B"
side_chat = "Alt+G"
new_side_chat = "Alt+M"
threads = "Alt+P"
tree = "Alt+Y"
focus_left = "Alt+H"
focus_right = "Alt+L"
"#,
    )
    .unwrap();
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj-a".into()),
        &cfg,
        WorkspaceState::in_memory(),
    );
    let env_state = Arc::new(Mutex::new(RegEnvState {
        projects: vec![ProjectRecord {
            id: "proj-a".into(),
            title: "Alpha".into(),
            workspace_root: "/tmp/a".into(),
            archived: false,
        }],
        branches_by_project: HashMap::from([(
            "proj-a".into(),
            vec![BranchInfo {
                name: "develop".into(),
                is_default: false,
                is_remote: false,
            }],
        )]),
        snapshots: HashMap::from([(
            "p1".into(),
            make_snapshot(
                make_meta("local", "p1", "proj-a", "P1", ThreadLineage::default()),
                "hi",
                AttentionState::Idle,
            ),
        )]),
        ..RegEnvState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(RegEnv {
        id: "local".into(),
        state: env_state,
    }));
    pane.sync_initial(&mut client).unwrap();

    // Ctrl+F must NOT open threads when overridden to Alt+P!
    pane.handle_key(key(KeyCode::Char('f'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.modal.is_none());
    pane.handle_key(key(KeyCode::Char('p'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(matches!(pane.modal, Some(Modal::ThreadPicker(_))));
    pane.modal = None;

    // Configured shortcut labels appear in Palette and Help.
    let mut term = Terminal::new(TestBackend::new(100, 26)).unwrap();
    let palette = CommandPaletteModal::with_shortcuts(&cfg.shortcuts);
    term.draw(|f| palette.render(f.area(), f, penguins::theme::Theme::detect()))
        .unwrap();
    assert!(buffer_text(&term).contains("Alt+P"));
    assert!(buffer_text(&term).contains("Alt+B"));
    let help = HelpModal::with_shortcuts(cfg.shortcuts.clone());
    term.draw(|f| help.render(f.area(), f, penguins::theme::Theme::detect()))
        .unwrap();
    assert!(buffer_text(&term).contains("Alt+Y"));

    // 2. Branch picker returns Branch (keeping CurrentCheckout) instead of forcing NewWorktree.
    let mut branch_modal = WorktreePickerModal::for_branch(
        vec![BranchInfo {
            name: "develop".into(),
            is_default: false,
            is_remote: false,
        }],
        None,
    );
    assert_eq!(
        branch_modal.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        ModalOutcome::Submit(ModalResult::Branch("develop".into()))
    );

    // 3. Narrow side overlay dismisses on Esc revealing parent without clobbering `open`/`preferred_width`.
    let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    pane.set_side_chat_width(50);
    pane.handle_key(key(KeyCode::Char('g'), KeyModifiers::ALT), &mut client)
        .unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(buffer_text(&narrow).contains("Side Chat (overlay)"));
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(!buffer_text(&narrow).contains("Side Chat (overlay)"));
    assert!(pane.side_chat.open);
    assert_eq!(pane.side_chat.preferred_width, 50);

    // 4. Narrow left sidebar overlay opens via Alt+B and closes cleanly.
    pane.handle_key(key(KeyCode::Char('b'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_none());

    // 5. `/tree` blocks mouse click bleed to behind it.
    pane.tree_modal = Some(TreeModal::new(Vec::new(), None));
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    )
    .unwrap();
    assert!(pane.tree_modal.is_some());
}
