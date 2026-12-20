use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, ShellSnapshot, ThreadShellRecord,
};
use penguins::hub::server::HubServer;
use penguins::protocol::{
    AttentionState, BranchInfo, CreateSideChatSpec, CreateThreadSpec, EnvironmentKind,
    EnvironmentSummary, HubClient, HubEvent, HubRequest, HubResponse, InteractionMode,
    ModelCatalogEntry, ModelOptionDef, ModelSelection, RequestResponse, RuntimeMode, SidebarAction,
    SidebarProjectNode, SidebarThreadNode, ThreadAttention, ThreadLineage, ThreadMeta,
    ThreadSnapshotData, TranscriptMessage, WorkspaceTarget,
};
use penguins::requests::RequestSnapshot;
use penguins::skills::Skill;
use penguins::state::{ProjectDefaults, WorkspaceState};
use penguins::tui::composer::ComposerFocus;
use penguins::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use penguins::tui::{StandaloneHubClient, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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

#[derive(Default)]
struct NavEnvState {
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: HashMap<String, ThreadSnapshotData>,
    created_threads: Vec<CreateThreadSpec>,
    created_side_chats: Vec<CreateSideChatSpec>,
    events: VecDeque<EnvEvent>,
}

struct NavFakeEnv {
    id: String,
    state: Arc<Mutex<NavEnvState>>,
    models: Vec<ModelCatalogEntry>,
}

impl Environment for NavFakeEnv {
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
        Ok(self.models.clone())
    }
    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![
            BranchInfo {
                name: "main".into(),
                is_default: true,
                is_remote: false,
            },
            BranchInfo {
                name: "feat/nav".into(),
                is_default: false,
                is_remote: false,
            },
        ])
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "added".into(),
            title: "added".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }
    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let mut st = self.state.lock().unwrap();
        let tid = format!("created-{}", st.created_threads.len() + 1);
        st.created_threads.push(spec.clone());
        let meta = make_meta(
            &self.id,
            &tid,
            &spec.project_id,
            "New chat",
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
        let sid = format!("side-{}", st.created_side_chats.len() + 1);
        st.created_side_chats.push(spec.clone());
        let meta = make_meta(
            &self.id,
            &sid,
            &spec.project_id,
            "Side chat",
            ThreadLineage {
                parent_thread_id: Some(spec.parent_thread_id.clone()),
                root_thread_id: Some(spec.parent_thread_id.clone()),
                relationship_to_parent: Some("fork".into()),
                side_chat: true,
                workflow_step: false,
                creation_source: Some("web".into()),
            },
        );
        st.threads.push(ThreadShellRecord {
            meta: meta.clone(),
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        });
        st.snapshots.insert(
            sid.clone(),
            make_snapshot(meta, &spec.prompt, AttentionState::Idle),
        );
        Ok(sid)
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<penguins::env::SendResult, EnvironmentError> {
        Ok(penguins::env::SendResult {
            thread_id: thread_id.into(),
            run_id: None,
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
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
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
        Ok(self.state.lock().unwrap().events.drain(..).collect())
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

#[test]
fn two_projects_keep_separate_defaults_drafts_and_create_one_thread_on_send() {
    let state = Arc::new(Mutex::new(NavEnvState {
        projects: vec![
            ProjectRecord {
                id: "proj-a".into(),
                title: "Alpha".into(),
                workspace_root: "/tmp/alpha".into(),
                archived: false,
            },
            ProjectRecord {
                id: "proj-b".into(),
                title: "Beta".into(),
                workspace_root: "/tmp/beta".into(),
                archived: false,
            },
        ],
        ..NavEnvState::default()
    }));
    let env = NavFakeEnv {
        id: "local".into(),
        state: Arc::clone(&state),
        models: sample_models(),
    };
    let mut client = StandaloneHubClient::new(Box::new(env));
    let config = Config::default();
    let mut pane = ThreadPane::new_with_state(
        "browse".into(),
        "local".into(),
        None,
        Some("proj-a".into()),
        &config,
        WorkspaceState::in_memory(),
    );
    pane.state.set_project_defaults(
        "local",
        "proj-a",
        ProjectDefaults {
            model: Some(ModelSelection {
                instance_id: "codex".into(),
                model: "gpt-6-luna".into(),
                options: BTreeMap::from([("reasoningEffort".into(), "low".into())]),
            }),
            branch: Some("main".into()),
            workspace: WorkspaceTarget::CurrentCheckout,
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Plan,
        },
    );
    pane.state.set_project_defaults(
        "local",
        "proj-b",
        ProjectDefaults {
            model: Some(ModelSelection {
                instance_id: "codex".into(),
                model: "gpt-6-luna".into(),
                options: BTreeMap::from([("reasoningEffort".into(), "high".into())]),
            }),
            branch: Some("feat/nav".into()),
            workspace: WorkspaceTarget::NewWorktree {
                base_ref: "feat/nav".into(),
                branch_name: Some("beta-work".into()),
            },
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        },
    );
    pane.sync_initial(&mut client).unwrap();
    pane.switch_thread("local".into(), None, Some("proj-a".into()), &mut client)
        .unwrap();
    assert_eq!(pane.composer.new_options.branch.as_deref(), Some("main"));
    assert_eq!(
        pane.composer
            .new_options
            .model
            .as_ref()
            .and_then(|m| m.options.get("reasoningEffort"))
            .map(String::as_str),
        Some("low")
    );
    pane.handle_paste("Draft for Alpha");

    pane.switch_thread("local".into(), None, Some("proj-b".into()), &mut client)
        .unwrap();
    assert_eq!(
        pane.composer.new_options.branch.as_deref(),
        Some("feat/nav")
    );
    assert_eq!(pane.composer.text(), "");
    pane.handle_paste("Draft for Beta");

    // Switching back restores Alpha's draft and creates zero empty Threads.
    pane.switch_thread("local".into(), None, Some("proj-a".into()), &mut client)
        .unwrap();
    assert_eq!(pane.composer.text(), "Draft for Alpha");
    assert!(state.lock().unwrap().created_threads.is_empty());

    // First send creates exactly one Thread in Alpha.
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    let created = state.lock().unwrap().created_threads.clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].project_id, "proj-a");
    assert_eq!(created[0].prompt, "Draft for Alpha");
    assert_eq!(created[0].branch.as_deref(), Some("main"));
    let _ = ComposerFocus::Input;
}

#[test]
fn side_chat_siblings_collapsed_badge_focus_stability_and_narrow_overlay() {
    let parent_meta = make_meta(
        "local",
        "p1",
        "proj",
        "Parent Thread",
        ThreadLineage::default(),
    );
    let side1_meta = make_meta(
        "local",
        "s1",
        "proj",
        "First Side",
        ThreadLineage {
            parent_thread_id: Some("p1".into()),
            root_thread_id: Some("p1".into()),
            relationship_to_parent: Some("fork".into()),
            side_chat: true,
            workflow_step: false,
            creation_source: Some("web".into()),
        },
    );
    let side2_meta = make_meta(
        "local",
        "s2",
        "proj",
        "Second Side",
        ThreadLineage {
            parent_thread_id: Some("p1".into()),
            root_thread_id: Some("p1".into()),
            relationship_to_parent: Some("fork".into()),
            side_chat: true,
            workflow_step: false,
            creation_source: Some("web".into()),
        },
    );

    let env_state = Arc::new(Mutex::new(NavEnvState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Penguins".into(),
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
                meta: side1_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: side2_meta.clone(),
                pending_request_ids: vec!["req-side".into()],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: HashMap::from([
            (
                "p1".into(),
                make_snapshot(parent_meta, "parent reply", AttentionState::Idle),
            ),
            (
                "s1".into(),
                make_snapshot(side1_meta, "side 1 reply", AttentionState::DoneUnread),
            ),
            (
                "s2".into(),
                make_snapshot(side2_meta.clone(), "side 2 reply", AttentionState::Blocked),
            ),
        ]),
        ..NavEnvState::default()
    }));
    let env = NavFakeEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
        models: sample_models(),
    };
    let mut client = StandaloneHubClient::new(Box::new(env));
    let config = Config {
        side_chat_width: 46,
        narrow_side_chat_cols: 100,
        ..Config::default()
    };
    let mut pane = ThreadPane::new_with_state(
        "browse".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &config,
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();

    // Collapsed badge shows both sibling count and blocked attention indicator!
    let badge = pane.side_chat.badge();
    assert_eq!(badge.count, 2);
    assert!(badge.blocked);
    assert!(!pane.side_chat.open);
    let mut term_wide = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term_wide.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(buffer_text(&term_wide).contains("Side 2 !"));

    // Incoming Side chat event NEVER steals focus from parent Composer.
    assert!(!pane.side_chat.focused);
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snapshot(
            side2_meta,
            "streaming...",
            AttentionState::Working,
        )),
        &mut client,
    )
    .unwrap();
    assert!(!pane.side_chat.focused);

    // Open Side chat sidebar, test narrow overlay does NOT clobber preferred_width or open state.
    pane.handle_key(key(KeyCode::Char('g'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.side_chat.open);
    assert!(pane.side_chat.focused);
    pane.set_side_chat_width(52);
    let mut term_narrow = Terminal::new(TestBackend::new(80, 28)).unwrap();
    term_narrow.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(buffer_text(&term_narrow).contains("Side Chat (overlay)"));
    assert_eq!(pane.side_chat.preferred_width, 52);
    assert!(pane.side_chat.open);

    // Alt+Left moves focus back to parent; Alt+Right moves focus to Side chat.
    pane.handle_key(key(KeyCode::Left, KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(!pane.side_chat.focused);
    pane.handle_key(key(KeyCode::Right, KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(pane.side_chat.focused);

    // New Side chat welcome does not create any Thread until first send.
    pane.handle_key(key(KeyCode::Char('n'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(pane.side_chat.new_mode);
    pane.side_chat.composer.set_draft("Side draft");
    assert!(env_state.lock().unwrap().created_side_chats.is_empty());
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(env_state.lock().unwrap().created_side_chats.len(), 1);
    assert_eq!(
        env_state.lock().unwrap().created_side_chats[0].parent_thread_id,
        "p1"
    );
    assert_eq!(
        env_state.lock().unwrap().created_side_chats[0].prompt,
        "Side draft"
    );
}

#[test]
fn tree_view_distinguishes_side_chats_and_subagents_and_opens_parent_with_side_chat() {
    let parent = make_meta(
        "local",
        "parent",
        "p1",
        "Main Work",
        ThreadLineage::default(),
    );
    let side = make_meta(
        "local",
        "side-1",
        "p1",
        "Quick Question",
        ThreadLineage {
            parent_thread_id: Some("parent".into()),
            root_thread_id: Some("parent".into()),
            relationship_to_parent: Some("fork".into()),
            side_chat: true,
            workflow_step: false,
            creation_source: Some("web".into()),
        },
    );
    let sub = make_meta(
        "local",
        "sub-1",
        "p1",
        "Helper Worker",
        ThreadLineage {
            parent_thread_id: Some("parent".into()),
            root_thread_id: Some("parent".into()),
            relationship_to_parent: Some("subagent".into()),
            side_chat: false,
            workflow_step: false,
            creation_source: Some("provider".into()),
        },
    );
    let projects = vec![SidebarProjectNode {
        env_id: "local".into(),
        id: "p1".into(),
        title: "Penguins".into(),
        workspace_root: "/tmp/p1".into(),
        threads: vec![SidebarThreadNode {
            meta: parent,
            attention: ThreadAttention::default(),
            children: vec![
                SidebarThreadNode {
                    meta: side,
                    attention: ThreadAttention {
                        state: AttentionState::DoneUnread,
                        ..ThreadAttention::default()
                    },
                    children: Vec::new(),
                },
                SidebarThreadNode {
                    meta: sub,
                    attention: ThreadAttention {
                        state: AttentionState::Working,
                        ..ThreadAttention::default()
                    },
                    children: Vec::new(),
                },
            ],
        }],
    }];
    let mut tree = TreeModal::new(projects, Some("parent"));
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| tree.render(f.area(), f, penguins::theme::Theme::detect()))
        .unwrap();
    let rendered = buffer_text(&term);
    assert!(rendered.contains("[Side chat]"));
    assert!(rendered.contains("[Provider subagent]"));

    // Initial selection prioritizes attention (`side-1` DoneUnread) over running (`sub-1`) and
    // idle current (`parent`), so Enter immediately opens parent alongside Side chat!
    assert_eq!(
        tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        TreeOutcome::Open(TreeSelection::SideChat {
            env_id: "local".into(),
            parent_thread_id: "parent".into(),
            side_chat_id: "side-1".into(),
        })
    );
}

#[test]
fn hub_adr0009_routes_switch_only_to_last_focused_chat_pane() {
    let p_meta = make_meta("local", "t-a", "proj", "Thread A", ThreadLineage::default());
    let b_meta = make_meta("local", "t-b", "proj", "Thread B", ThreadLineage::default());
    let env_state = Arc::new(Mutex::new(NavEnvState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Penguins".into(),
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
                meta: b_meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: HashMap::from([
            (
                "t-a".into(),
                make_snapshot(p_meta, "A", AttentionState::Idle),
            ),
            (
                "t-b".into(),
                make_snapshot(b_meta, "B", AttentionState::Idle),
            ),
        ]),
        ..NavEnvState::default()
    }));
    let env = NavFakeEnv {
        id: "local".into(),
        state: env_state,
        models: sample_models(),
    };
    let sock = PathBuf::from(format!("/tmp/penguins-nav-hub-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let server = Arc::new(HubServer::new(&sock, vec![Box::new(env)]).with_state_path(None));
    let srv = Arc::clone(&server);
    let handle = thread::spawn(move || srv.run());
    let mut ready = false;
    for _ in 0..40 {
        if let Ok(mut c) = penguins::hub::client::UnixSocketHubClient::connect(&sock)
            && matches!(c.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ready);

    let mut pane1 = penguins::hub::client::UnixSocketHubClient::connect(&sock).unwrap();
    let mut pane2 = penguins::hub::client::UnixSocketHubClient::connect(&sock).unwrap();
    let mut sidebar = penguins::hub::client::UnixSocketHubClient::connect(&sock).unwrap();

    pane1
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("t-a".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();
    pane2
        .request(HubRequest::SubscribeThread {
            pane_id: "browse-2".into(),
            env_id: "local".into(),
            thread_id: Some("t-a".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();
    pane2
        .request(HubRequest::NotifyPaneFocus {
            pane_id: "browse-2".into(),
            window_id: None,
        })
        .unwrap();
    sidebar.request(HubRequest::SubscribeSidebar).unwrap();

    sidebar
        .request(HubRequest::SidebarAction(SidebarAction::Open {
            env_id: "local".into(),
            thread_id: "t-b".into(),
        }))
        .unwrap();

    assert!(matches!(
        pane2.poll_event(Duration::from_secs(1)).unwrap(),
        Some(HubEvent::SwitchPaneTarget { thread_id: Some(tid), .. }) if tid == "t-b"
    ));
    // Neighboring pane `browse` receives NO SwitchPaneTarget event (live SidebarUpdated is allowed).
    let mut got_switch = false;
    while let Ok(Some(ev)) = pane1.poll_event(Duration::from_millis(80)) {
        if matches!(ev, HubEvent::SwitchPaneTarget { .. }) {
            got_switch = true;
        }
    }
    assert!(!got_switch);

    server.shutdown();
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(sock.with_extension("lock"));
}
