//! Regression tests for `/model <provider/model>` (main & side chat) and `/thread <number>`.

use penguins::config::Config;
use penguins::protocol::{
    AttentionState, HubClient, HubEvent, HubRequest, HubResponse, InteractionMode,
    ModelCatalogEntry, ModelOptionDef, ModelSelection, RuntimeMode, SidebarProjectNode,
    SidebarSnapshot, SidebarThreadNode, ThreadAttention, ThreadCommand, ThreadLineage, ThreadMeta,
    ThreadSnapshotData,
};
use penguins::state::WorkspaceState;
use penguins::tui::modals::Modal;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_and_submit(pane: &mut ThreadPane, text: &str, client: &mut dyn HubClient) {
    for ch in text.chars() {
        pane.handle_key(key(KeyCode::Char(ch)), client).unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), client).unwrap();
}

fn render_text(pane: &mut ThreadPane) -> String {
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            pane.render(f, area);
        })
        .unwrap();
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

fn sample_models() -> Vec<ModelCatalogEntry> {
    vec![
        ModelCatalogEntry {
            instance_id: "openai".into(),
            provider_name: "OpenAI".into(),
            slug: "gpt-5".into(),
            display_name: "GPT-5".into(),
            options: vec![ModelOptionDef {
                id: "reasoningEffort".into(),
                label: "Reasoning".into(),
                values: vec!["low".into(), "medium".into(), "high".into()],
                default: Some("medium".into()),
            }],
        },
        ModelCatalogEntry {
            instance_id: "anthropic".into(),
            provider_name: "Anthropic".into(),
            slug: "claude-sonnet-4".into(),
            display_name: "Claude Sonnet 4".into(),
            options: Vec::new(),
        },
        ModelCatalogEntry {
            instance_id: "openrouter".into(),
            provider_name: "OpenRouter".into(),
            slug: "anthropic/claude-3.5".into(),
            display_name: "Claude 3.5 (OR)".into(),
            options: Vec::new(),
        },
    ]
}

fn make_meta(env_id: &str, project_id: &str, thread_id: &str, title: &str) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "completed".into(),
        active_run_id: None,
        parent_thread_id: None,
        lineage: ThreadLineage::default(),
        worktree_path: None,
        branch: Some("main".into()),
        model: Some(ModelSelection {
            instance_id: "openai".into(),
            model: "gpt-5".into(),
            options: BTreeMap::from([("reasoningEffort".into(), "high".into())]),
        }),
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: None,
    }
}

fn make_side_meta(env_id: &str, project_id: &str, parent_id: &str, side_id: &str) -> ThreadMeta {
    let mut meta = make_meta(env_id, project_id, side_id, "Side question");
    meta.parent_thread_id = Some(parent_id.into());
    meta.lineage = ThreadLineage {
        parent_thread_id: Some(parent_id.into()),
        root_thread_id: Some(parent_id.into()),
        side_chat: true,
        ..ThreadLineage::default()
    };
    meta
}

fn make_snapshot(meta: ThreadMeta) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta,
        project_root: "/tmp/proj".into(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    }
}

fn sample_sidebar() -> SidebarSnapshot {
    let p1 = make_meta("local", "proj-1", "t1", "Alpha thread");
    let s1 = make_side_meta("local", "proj-1", "t1", "s1");
    let p2 = make_meta("local", "proj-1", "t2", "Beta thread");
    let p3 = make_meta("local", "proj-2", "t3", "Gamma thread");
    SidebarSnapshot {
        environments: Vec::new(),
        projects: vec![
            SidebarProjectNode {
                env_id: "local".into(),
                id: "proj-1".into(),
                title: "Proj One".into(),
                workspace_root: "/tmp/proj-1".into(),
                threads: vec![
                    SidebarThreadNode {
                        meta: p1,
                        attention: ThreadAttention {
                            state: AttentionState::Idle,
                            ..ThreadAttention::default()
                        },
                        children: vec![SidebarThreadNode {
                            meta: s1,
                            attention: ThreadAttention::default(),
                            children: Vec::new(),
                        }],
                    },
                    SidebarThreadNode {
                        meta: p2,
                        attention: ThreadAttention::default(),
                        children: Vec::new(),
                    },
                ],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "proj-2".into(),
                title: "Proj Two".into(),
                workspace_root: "/tmp/proj-2".into(),
                threads: vec![SidebarThreadNode {
                    meta: p3,
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                }],
            },
        ],
        workflows: Vec::new(),
        focused_thread_id: Some("t1".into()),
        open_window_thread_ids: Vec::new(),
    }
}

struct FakeHub {
    requests: Vec<HubRequest>,
    models: Vec<ModelCatalogEntry>,
    models_error: Option<String>,
    set_model_error: Option<String>,
    sidebar: SidebarSnapshot,
    snapshots: BTreeMap<String, ThreadSnapshotData>,
    events: VecDeque<HubEvent>,
}

impl FakeHub {
    fn new(models: Vec<ModelCatalogEntry>, sidebar: SidebarSnapshot) -> Self {
        let mut snapshots = BTreeMap::new();
        snapshots.insert(
            "t1".into(),
            make_snapshot(make_meta("local", "proj-1", "t1", "Alpha thread")),
        );
        snapshots.insert(
            "t2".into(),
            make_snapshot(make_meta("local", "proj-1", "t2", "Beta thread")),
        );
        snapshots.insert(
            "t3".into(),
            make_snapshot(make_meta("local", "proj-2", "t3", "Gamma thread")),
        );
        snapshots.insert(
            "s1".into(),
            make_snapshot(make_side_meta("local", "proj-1", "t1", "s1")),
        );
        Self {
            requests: Vec::new(),
            models,
            models_error: None,
            set_model_error: None,
            sidebar,
            snapshots,
            events: VecDeque::new(),
        }
    }

    fn set_model_calls(&self) -> Vec<(&str, &ModelSelection)> {
        self.requests
            .iter()
            .filter_map(|req| match req {
                HubRequest::ThreadCommand(ThreadCommand::SetModel {
                    thread_id, model, ..
                }) => Some((thread_id.as_str(), model)),
                _ => None,
            })
            .collect()
    }
}

impl HubClient for FakeHub {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        match req {
            HubRequest::ListModels { .. } => {
                if let Some(err) = &self.models_error {
                    Ok(HubResponse::Error(err.clone()))
                } else {
                    Ok(HubResponse::Models(self.models.clone()))
                }
            }
            HubRequest::GetSidebarSnapshot => Ok(HubResponse::Sidebar(self.sidebar.clone())),
            HubRequest::SubscribeThread { thread_id, .. } => Ok(HubResponse::Thread(
                thread_id.and_then(|id| self.snapshots.get(&id).cloned()),
            )),
            HubRequest::SubscribeSideChat { thread_id, .. } => Ok(HubResponse::Thread(
                thread_id.and_then(|id| self.snapshots.get(&id).cloned()),
            )),
            HubRequest::ThreadCommand(ThreadCommand::SetModel { .. }) => {
                if let Some(err) = &self.set_model_error {
                    Ok(HubResponse::Error(err.clone()))
                } else {
                    Ok(HubResponse::Ok)
                }
            }
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(self.events.pop_front())
    }
}

fn new_main_pane(thread_id: Option<&str>) -> ThreadPane {
    let mut pane = ThreadPane::new_with_state(
        "pane-1".into(),
        "local".into(),
        thread_id.map(str::to_owned),
        Some("proj-1".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    if let Some(tid) = thread_id {
        pane.apply_snapshot(make_snapshot(make_meta(
            "local",
            "proj-1",
            tid,
            "Alpha thread",
        )));
    } else {
        pane.composer.new_thread_mode = true;
    }
    pane
}

fn open_existing_side_chat(pane: &mut ThreadPane, hub: &mut FakeHub) {
    pane.side_chat.open = true;
    pane.side_chat.focused = true;
    pane.side_chat.new_mode = false;
    pane.side_chat.selected_id = Some("s1".into());
    pane.side_chat
        .apply_snapshot(hub.snapshots.get("s1").unwrap().clone());
}

fn open_new_side_chat(pane: &mut ThreadPane) {
    pane.side_chat.open = true;
    pane.side_chat.focused = true;
    pane.side_chat.new_mode = true;
    pane.side_chat.selected_id = None;
}

#[test]
fn main_chat_model_command_selects_provider_model_and_loads_catalog() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    // Initially models are empty: /model must fetch ListModels and apply selection.
    assert!(pane.models.is_empty());
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);

    assert!(
        pane.modal.is_none(),
        "argument should select without opening picker"
    );
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "t1",
            &ModelSelection {
                instance_id: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                options: BTreeMap::new(),
            }
        )]
    );
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("Model set to Claude Sonnet 4"),
        "got:\n{rendered}"
    );

    // Case-insensitive match + provider slug containing '/'.
    hub.requests.clear();
    type_and_submit(
        &mut pane,
        "/model OpenRouter/Anthropic/Claude-3.5",
        &mut hub,
    );
    assert!(pane.modal.is_none());
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "t1",
            &ModelSelection {
                instance_id: "openrouter".into(),
                model: "anthropic/claude-3.5".into(),
                options: BTreeMap::new(),
            }
        )]
    );

    // Re-selecting the active model preserves its existing options like ModelPickerModal.
    hub.requests.clear();
    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "t1",
            &ModelSelection {
                instance_id: "openai".into(),
                model: "gpt-5".into(),
                options: BTreeMap::from([("reasoningEffort".into(), "high".into())]),
            }
        )]
    );
}

#[test]
fn main_chat_model_command_new_thread_and_no_arg_behavior() {
    let mut pane = new_main_pane(None);
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    assert_eq!(
        pane.composer.new_options.model,
        Some(ModelSelection {
            instance_id: "openai".into(),
            model: "gpt-5".into(),
            options: BTreeMap::from([("reasoningEffort".into(), "medium".into())]),
        })
    );

    // No-argument /model preserves picker behavior.
    type_and_submit(&mut pane, "/model", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ModelPicker(_))));
}

#[test]
fn side_chat_model_command_targets_side_chat_and_preserves_no_arg() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    open_existing_side_chat(&mut pane, &mut hub);

    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "s1",
            &ModelSelection {
                instance_id: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                options: BTreeMap::new(),
            }
        )]
    );
    assert!(pane.composer.new_options.model.is_none());

    // No-argument /model in side chat opens picker targeting side chat.
    hub.requests.clear();
    type_and_submit(&mut pane, "/model", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ModelPicker(_))));
    pane.handle_key(key(KeyCode::Down), &mut hub).unwrap();
    pane.handle_key(key(KeyCode::Enter), &mut hub).unwrap();
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "s1",
            &ModelSelection {
                instance_id: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                options: BTreeMap::new(),
            }
        )]
    );

    // Main chat /model after side chat picker must clear stale side targeting.
    hub.requests.clear();
    pane.side_chat.focused = false;
    type_and_submit(&mut pane, "/model", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ModelPicker(_))));
    pane.handle_key(key(KeyCode::Down), &mut hub).unwrap();
    pane.handle_key(key(KeyCode::Enter), &mut hub).unwrap();
    assert_eq!(hub.set_model_calls().len(), 1);
    assert_eq!(hub.set_model_calls()[0].0, "t1");
}

#[test]
fn side_chat_model_command_new_mode_and_missing_target() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    open_new_side_chat(&mut pane);

    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    assert_eq!(
        pane.side_chat.composer.new_options.model,
        Some(ModelSelection {
            instance_id: "anthropic".into(),
            model: "claude-sonnet-4".into(),
            options: BTreeMap::new(),
        })
    );
    assert!(pane.composer.new_options.model.is_none());

    // Missing side chat selection fails with a clear toast and does not touch main chat.
    pane.side_chat.new_mode = false;
    pane.side_chat.selected_id = None;
    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("No Side chat selected"),
        "got:\n{rendered}"
    );
}

#[test]
fn model_command_validates_format_unknown_ambiguous_and_hub_errors() {
    // 1. Invalid format (missing provider, empty parts, trailing tokens).
    for bad in ["gpt-5", "openai/", "/gpt-5", "openai/gpt-5 extra"] {
        let mut pane = new_main_pane(Some("t1"));
        let mut hub = FakeHub::new(sample_models(), sample_sidebar());
        type_and_submit(&mut pane, &format!("/model {bad}"), &mut hub);
        assert!(pane.modal.is_none());
        assert!(hub.set_model_calls().is_empty());
        let rendered = render_text(&mut pane);
        assert!(
            rendered.contains("expected provider/model"),
            "expected format error for '{bad}', got:\n{rendered}"
        );
    }

    // 2. Unknown provider/model in main and side chat.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/model openai/nonexistent", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("Unknown model"), "got:\n{rendered}");

    open_existing_side_chat(&mut pane, &mut hub);
    type_and_submit(&mut pane, "/model openai/nonexistent", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("Unknown model"), "got:\n{rendered}");

    // 3. Ambiguous case-insensitive match.
    let mut dup_models = sample_models();
    dup_models.push(ModelCatalogEntry {
        instance_id: "OpenAI".into(),
        provider_name: "OpenAI Upper".into(),
        slug: "GPT-5".into(),
        display_name: "GPT-5 Upper".into(),
        options: Vec::new(),
    });
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(dup_models, sample_sidebar());
    type_and_submit(&mut pane, "/model OPENAI/gpt-5", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("Ambiguous model"), "got:\n{rendered}");

    // 4. ListModels Hub error.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(Vec::new(), sample_sidebar());
    hub.models_error = Some("catalog offline".into());
    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("catalog offline"), "got:\n{rendered}");

    // 5. Empty model catalog.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(Vec::new(), sample_sidebar());
    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert!(pane.modal.is_none());
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("No models available"), "got:\n{rendered}");

    // 6. SetModel Hub error surfaces instead of success toast.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    hub.set_model_error = Some("provider rejected".into());
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("provider rejected"), "got:\n{rendered}");
    assert!(!rendered.contains("Model set to"), "got:\n{rendered}");
}

#[test]
fn thread_command_selects_thread_and_side_chat_by_one_based_index() {
    // Order from sample_sidebar(): 1=t1, 2=s1 (side chat of t1), 3=t2, 4=t3.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    type_and_submit(&mut pane, "/thread 3", &mut hub);
    assert!(pane.modal.is_none(), "valid /thread should not open picker");
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));

    // Cross-project thread index.
    type_and_submit(&mut pane, "/thread 4", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(pane.thread_id.as_deref(), Some("t3"));

    // Side chat entry routes through ThreadPickerModal's ModalResult::SideChat path.
    type_and_submit(&mut pane, "/thread 2", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(pane.thread_id.as_deref(), Some("t1"));
    assert!(pane.side_chat.open);
    assert!(pane.side_chat.focused);
    assert_eq!(pane.side_chat.selected_id.as_deref(), Some("s1"));

    // Works from focused side chat composer too.
    type_and_submit(&mut pane, "/thread 3", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));
}

#[test]
fn thread_command_validates_index_and_handles_empty_sidebar() {
    for bad in [
        "0",
        "-1",
        "+1",
        "abc",
        "1 extra",
        "9999999999999999999999999",
    ] {
        let mut pane = new_main_pane(Some("t1"));
        let mut hub = FakeHub::new(sample_models(), sample_sidebar());
        type_and_submit(&mut pane, &format!("/thread {bad}"), &mut hub);
        assert!(pane.modal.is_none());
        assert_eq!(pane.thread_id.as_deref(), Some("t1"));
        let rendered = render_text(&mut pane);
        assert!(
            rendered.contains("Invalid thread number"),
            "expected invalid number error for '{bad}', got:\n{rendered}"
        );
    }

    // Out-of-range index.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/thread 9", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(pane.thread_id.as_deref(), Some("t1"));
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("1-4"), "got:\n{rendered}");

    // Empty sidebar.
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), SidebarSnapshot::default());
    type_and_submit(&mut pane, "/thread 1", &mut hub);
    assert!(pane.modal.is_none());
    assert_eq!(pane.thread_id.as_deref(), Some("t1"));
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("No threads available"),
        "got:\n{rendered}"
    );

    // /threads still opens the picker modal as before.
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/threads", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ThreadPicker(_))));
}

fn list_models_count(hub: &FakeHub) -> usize {
    hub.requests
        .iter()
        .filter(|req| matches!(req, HubRequest::ListModels { .. }))
        .count()
}

fn reordered_sidebar_without_side_chat() -> SidebarSnapshot {
    let p1 = make_meta("local", "proj-1", "t1", "Alpha thread");
    let p2 = make_meta("local", "proj-1", "t2", "Beta thread");
    let p3 = make_meta("local", "proj-2", "t3", "Gamma thread");
    SidebarSnapshot {
        environments: Vec::new(),
        projects: vec![
            SidebarProjectNode {
                env_id: "local".into(),
                id: "proj-2".into(),
                title: "Proj Two".into(),
                workspace_root: "/tmp/proj-2".into(),
                threads: vec![SidebarThreadNode {
                    meta: p3,
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                }],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "proj-1".into(),
                title: "Proj One".into(),
                workspace_root: "/tmp/proj-1".into(),
                threads: vec![
                    SidebarThreadNode {
                        meta: p2,
                        attention: ThreadAttention::default(),
                        children: Vec::new(),
                    },
                    SidebarThreadNode {
                        meta: p1,
                        attention: ThreadAttention::default(),
                        children: Vec::new(),
                    },
                ],
            },
        ],
        workflows: Vec::new(),
        focused_thread_id: Some("t3".into()),
        open_window_thread_ids: Vec::new(),
    }
}

#[test]
fn threads_picker_shows_stable_one_based_numbers_through_filtering() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    type_and_submit(&mut pane, "/threads", &mut hub);
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("1. [idle] Alpha thread"),
        "expected item 1 label, got:\n{rendered}"
    );
    assert!(
        rendered.contains("2. [idle] Side question"),
        "expected item 2 label, got:\n{rendered}"
    );
    assert!(
        rendered.contains("3. [idle] Beta thread"),
        "expected item 3 label, got:\n{rendered}"
    );
    assert!(
        rendered.contains("4. [idle] Gamma thread"),
        "expected item 4 label, got:\n{rendered}"
    );

    // Filtering preserves original one-based numbers instead of renumbering to 1.
    for ch in "gamma".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut hub).unwrap();
    }
    let filtered_gamma = render_text(&mut pane);
    assert!(
        filtered_gamma.contains("4. [idle] Gamma thread"),
        "filtered Gamma must keep number 4, got:\n{filtered_gamma}"
    );
    assert!(
        !filtered_gamma.contains("1. [idle] Gamma thread"),
        "filtered Gamma must not renumber to 1, got:\n{filtered_gamma}"
    );

    // Clear filter and filter to side chat: must keep number 2.
    for _ in 0..5 {
        pane.handle_key(key(KeyCode::Backspace), &mut hub).unwrap();
    }
    for ch in "side".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut hub).unwrap();
    }
    let filtered_side = render_text(&mut pane);
    assert!(
        filtered_side.contains("2. [idle] Side question"),
        "filtered side chat must keep number 2, got:\n{filtered_side}"
    );
    assert!(
        !filtered_side.contains("1. [idle] Side question"),
        "filtered side chat must not renumber to 1, got:\n{filtered_side}"
    );
}

#[test]
fn thread_command_preserves_displayed_number_map_across_refresh_and_rejects_disappeared() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    // Display map: 1=t1, 2=s1, 3=t2, 4=t3.
    type_and_submit(&mut pane, "/threads", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ThreadPicker(_))));
    pane.handle_key(key(KeyCode::Esc), &mut hub).unwrap();
    assert!(pane.modal.is_none());

    // Reorder sidebar and remove side chat s1: refreshed order is [t3, t2, t1].
    hub.sidebar = reordered_sidebar_without_side_chat();

    // /thread 3 must still resolve to t2 (not t1).
    type_and_submit(&mut pane, "/thread 3", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));

    // /thread 4 must still resolve to t3 even though refreshed sidebar only has 3 items.
    type_and_submit(&mut pane, "/thread 4", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t3"));

    // /thread 2 mapped to disappeared s1: must reject instead of opening t2.
    type_and_submit(&mut pane, "/thread 2", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t3"));
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("no longer available"),
        "expected disappeared-target rejection, got:\n{rendered}"
    );

    // /thread 5 is out of range for the displayed 1-4 map.
    type_and_submit(&mut pane, "/thread 5", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t3"));
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("1-4"), "got:\n{rendered}");

    // Replace disappeared t1 with brand-new t4 at slot 1: /thread 1 must reject t1.
    let t4 = make_meta("local", "proj-1", "t4", "Delta thread");
    hub.snapshots.insert("t4".into(), make_snapshot(t4.clone()));
    hub.sidebar = SidebarSnapshot {
        environments: Vec::new(),
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "proj-1".into(),
            title: "Proj One".into(),
            workspace_root: "/tmp/proj-1".into(),
            threads: vec![
                SidebarThreadNode {
                    meta: t4,
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                },
                SidebarThreadNode {
                    meta: make_meta("local", "proj-2", "t3", "Gamma thread"),
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                },
                SidebarThreadNode {
                    meta: make_meta("local", "proj-1", "t2", "Beta thread"),
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                },
            ],
        }],
        workflows: Vec::new(),
        focused_thread_id: Some("t3".into()),
        open_window_thread_ids: Vec::new(),
    };
    type_and_submit(&mut pane, "/thread 1", &mut hub);
    assert_eq!(
        pane.thread_id.as_deref(),
        Some("t3"),
        "must not substitute new thread t4 for disappeared t1"
    );
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("no longer available"),
        "expected disappeared-target rejection for t1, got:\n{rendered}"
    );

    // Explicitly reopening /threads refreshes the displayed map to [t4, t3, t2].
    type_and_submit(&mut pane, "/threads", &mut hub);
    let reopened = render_text(&mut pane);
    assert!(
        reopened.contains("1. [idle] Delta thread"),
        "expected refreshed item 1 Delta thread, got:\n{reopened}"
    );
    pane.handle_key(key(KeyCode::Esc), &mut hub).unwrap();
    type_and_submit(&mut pane, "/thread 1", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t4"));
}

#[test]
fn thread_command_without_prior_picker_also_preserves_map_across_reorder() {
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());

    // First /thread establishes map 1=t1, 2=s1, 3=t2, 4=t3.
    type_and_submit(&mut pane, "/thread 3", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));

    // Sidebar reorders and drops s1.
    hub.sidebar = reordered_sidebar_without_side_chat();

    // /thread 3 still opens t2; /thread 2 rejects disappeared s1.
    type_and_submit(&mut pane, "/thread 3", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));

    type_and_submit(&mut pane, "/thread 2", &mut hub);
    assert_eq!(pane.thread_id.as_deref(), Some("t2"));
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("no longer available"), "got:\n{rendered}");
}

#[test]
fn model_command_refreshes_stale_catalog_once_on_miss() {
    let stale = vec![sample_models()[0].clone()]; // only openai/gpt-5

    // 1. Stale cache misses new model -> refreshes once and selects it (main chat).
    let mut pane = new_main_pane(Some("t1"));
    pane.models = stale.clone();
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert_eq!(
        hub.set_model_calls(),
        vec![(
            "t1",
            &ModelSelection {
                instance_id: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                options: BTreeMap::new(),
            }
        )]
    );

    // 2. Cached hit does not trigger ListModels refresh.
    hub.requests.clear();
    type_and_submit(&mut pane, "/model openai/gpt-5", &mut hub);
    assert_eq!(list_models_count(&hub), 0);

    // 3. Stale cache misses in side chat -> refreshes once and targets side chat.
    let mut pane = new_main_pane(Some("t1"));
    pane.models = stale.clone();
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    open_existing_side_chat(&mut pane, &mut hub);
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert_eq!(hub.set_model_calls().len(), 1);
    assert_eq!(hub.set_model_calls()[0].0, "s1");

    // 4. Stale cache + still-unknown model -> refreshes exactly ONCE.
    let mut pane = new_main_pane(Some("t1"));
    pane.models = stale.clone();
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/model openai/nonexistent", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("Unknown model"), "got:\n{rendered}");

    // 5. Empty cache + unknown model -> fetches exactly ONCE (no double fetch).
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/model openai/nonexistent", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("Unknown model"), "got:\n{rendered}");

    // 6. Invalid format does not trigger ListModels.
    let mut pane = new_main_pane(Some("t1"));
    pane.models = stale.clone();
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    type_and_submit(&mut pane, "/model gpt-5", &mut hub);
    assert_eq!(list_models_count(&hub), 0);

    // 7. Refresh error on miss surfaces error without calling SetModel.
    let mut pane = new_main_pane(Some("t1"));
    pane.models = stale;
    let mut hub = FakeHub::new(sample_models(), sample_sidebar());
    hub.models_error = Some("catalog offline".into());
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("catalog offline"), "got:\n{rendered}");

    // 8. Refresh returning empty catalog on miss surfaces no-models message.
    let mut pane = new_main_pane(Some("t1"));
    pane.models = vec![sample_models()[0].clone()];
    let mut hub = FakeHub::new(Vec::new(), sample_sidebar());
    type_and_submit(&mut pane, "/model anthropic/claude-sonnet-4", &mut hub);
    assert_eq!(list_models_count(&hub), 1);
    assert!(hub.set_model_calls().is_empty());
    let rendered = render_text(&mut pane);
    assert!(rendered.contains("No models available"), "got:\n{rendered}");
}

#[test]
fn model_picker_shows_qualified_provider_model_identifiers() {
    let mut models = sample_models();
    models.push(ModelCatalogEntry {
        instance_id: "openrouter".into(),
        provider_name: "OpenRouter".into(),
        slug: "google/gemini-3-pro".into(),
        display_name: "Gemini 3 Pro Extremely Verbose Display Name For Truncation Check".into(),
        options: Vec::new(),
    });
    let mut pane = new_main_pane(Some("t1"));
    let mut hub = FakeHub::new(models, sample_sidebar());

    type_and_submit(&mut pane, "/model", &mut hub);
    assert!(matches!(pane.modal, Some(Modal::ModelPicker(_))));
    let rendered = render_text(&mut pane);
    assert!(
        rendered.contains("openai/gpt-5"),
        "expected qualified openai/gpt-5, got:\n{rendered}"
    );
    assert!(
        rendered.contains("anthropic/claude-sonnet-4"),
        "expected qualified anthropic/claude-sonnet-4, got:\n{rendered}"
    );
    assert!(
        rendered.contains("openrouter/anthropic/claude-3.5"),
        "expected qualified openrouter/anthropic/claude-3.5, got:\n{rendered}"
    );
    assert!(
        rendered.contains("openrouter/google/gemini-3-pro"),
        "expected long display name not to hide qualified id, got:\n{rendered}"
    );
}
