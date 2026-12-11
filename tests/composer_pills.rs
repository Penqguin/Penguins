use penguins::files::FileIndex;
use penguins::models::{catalog_entries, default_selection, format_model_selection};
use penguins::protocol::{
    BranchInfo, InteractionMode, ModelCatalogEntry, ModelOptionDef, QueuedMessage, RuntimeMode,
    WorkspaceTarget,
};
use penguins::skills::{Skill, SkillIndex};
use penguins::theme::Theme;
use penguins::tui::composer::{ComposerAction, ComposerFocus, ComposerState, NewThreadOptions};
use penguins::tui::modals::{
    Modal, ModalOutcome, ModalResult, ModelPickerModal, WorktreePickerModal,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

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

fn sample_models() -> Vec<ModelCatalogEntry> {
    catalog_entries(&json!({
        "providers": [
            {
                "instanceId": "codex",
                "displayName": "Codex",
                "enabled": true,
                "models": [
                    {
                        "slug": "gpt-6-luna",
                        "name": "GPT-6 Luna",
                        "capabilities": {
                            "reasoningEffortLevels": ["low", "medium", "high"],
                            "defaultReasoningEffort": "medium"
                        }
                    }
                ]
            },
            {
                "instanceId": "disabled",
                "enabled": false,
                "models": [{"slug": "hidden", "name": "Hidden"}]
            }
        ]
    }))
}

#[test]
fn models_catalog_entries_parses_provider_options_and_formats_selection() {
    let entries = sample_models();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].qualified_name(), "codex/gpt-6-luna");
    assert_eq!(
        entries[0].options,
        vec![ModelOptionDef {
            id: "reasoningEffort".into(),
            label: "Reasoning".into(),
            values: vec!["low".into(), "medium".into(), "high".into()],
            default: Some("medium".into()),
        }]
    );
    let sel = default_selection(&entries[0]);
    assert_eq!(
        sel.options.get("reasoningEffort").map(String::as_str),
        Some("medium")
    );
    assert_eq!(
        format_model_selection(&sel, &entries),
        "GPT-6 Luna (medium)"
    );
}

#[test]
fn new_thread_pills_configure_worktree_model_and_modes_and_render_in_test_backend() {
    let models = sample_models();
    let mut state = ComposerState::new();
    state.enter_new_thread_mode(NewThreadOptions::default());

    let mut files = FileIndex::new(String::new());
    let mut skills = SkillIndex::from_skills(Vec::new());

    // Cycle RuntimeMode via Shift+Tab -> pill 2 -> Space, then InteractionMode via pill 3 -> Space.
    state.handle_key(
        key(KeyCode::BackTab),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.focus, ComposerFocus::Pills(0));
    state.handle_key(
        key(KeyCode::Right),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    state.handle_key(
        key(KeyCode::Right),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.focus, ComposerFocus::Pills(2));
    let act = state.handle_key(
        key(KeyCode::Char(' ')),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(act, ComposerAction::None);
    assert_eq!(
        state.new_options.runtime_mode,
        RuntimeMode::ApprovalRequired
    );

    state.handle_key(
        key(KeyCode::Right),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    let act = state.handle_key(
        key(KeyCode::Enter),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(act, ComposerAction::None);
    assert_eq!(state.new_options.interaction_mode, InteractionMode::Plan);

    // Alt+r / Alt+i in /new mode also mutate new_options directly (once) and return None.
    assert_eq!(
        state.handle_key(
            key_mod(KeyCode::Char('r'), KeyModifiers::ALT),
            true,
            "",
            false,
            &[],
            &mut files,
            &mut skills,
        ),
        ComposerAction::None
    );
    assert_eq!(state.new_options.runtime_mode, RuntimeMode::AutoAcceptEdits);
    assert_eq!(
        state.handle_key(
            key_mod(KeyCode::Char('i'), KeyModifiers::ALT),
            true,
            "",
            false,
            &[],
            &mut files,
            &mut skills,
        ),
        ComposerAction::None
    );
    assert_eq!(state.new_options.interaction_mode, InteractionMode::Default);
    // Toggle back to Plan for the rest of the test assertions.
    let _ = state.handle_key(
        key_mod(KeyCode::Char('i'), KeyModifiers::ALT),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    // Cycle runtime mode back to ApprovalRequired (AutoAcceptEdits -> FullAccess -> ApprovalRequired).
    let _ = state.handle_key(
        key_mod(KeyCode::Char('r'), KeyModifiers::ALT),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    let _ = state.handle_key(
        key_mod(KeyCode::Char('r'), KeyModifiers::ALT),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(
        state.new_options.runtime_mode,
        RuntimeMode::ApprovalRequired
    );
    assert_eq!(state.new_options.interaction_mode, InteractionMode::Plan);

    // Return to input and open Worktree picker via Alt+w.
    state.handle_key(
        key(KeyCode::Esc),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.focus, ComposerFocus::Input);
    assert_eq!(
        state.handle_key(
            key_mod(KeyCode::Char('w'), KeyModifiers::ALT),
            true,
            "",
            false,
            &[],
            &mut files,
            &mut skills
        ),
        ComposerAction::OpenWorktreePicker
    );

    // Use WorktreePickerModal: select base branch and enter custom branch name.
    let mut wt_modal = Modal::WorktreePicker(WorktreePickerModal::new(
        vec![
            BranchInfo {
                name: "main".into(),
                is_default: true,
                is_remote: false,
            },
            BranchInfo {
                name: "origin/dev".into(),
                is_default: false,
                is_remote: true,
            },
        ],
        &state.new_options.workspace,
    ));
    assert_eq!(
        wt_modal.handle_key(key(KeyCode::Tab)),
        ModalOutcome::Continue
    );
    for ch in "feat/alt-tui".chars() {
        assert_eq!(
            wt_modal.handle_key(key(KeyCode::Char(ch))),
            ModalOutcome::Continue
        );
    }
    let ModalOutcome::Submit(ModalResult::Worktree(target)) =
        wt_modal.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected worktree submit");
    };
    assert_eq!(
        target,
        WorkspaceTarget::NewWorktree {
            base_ref: "main".into(),
            branch_name: Some("feat/alt-tui".into()),
        }
    );
    state.new_options.workspace = target;

    // Use ModelPickerModal: cycle reasoningEffort from medium -> high.
    let mut model_modal = Modal::ModelPicker(ModelPickerModal::new(models.clone(), None));
    assert_eq!(
        model_modal.handle_key(key(KeyCode::Right)),
        ModalOutcome::Continue
    );
    let ModalOutcome::Submit(ModalResult::Model(selection)) =
        model_modal.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected model submit");
    };
    assert_eq!(
        selection.options.get("reasoningEffort").map(String::as_str),
        Some("high")
    );
    state.new_options.model = Some(selection);

    // Render pills in TestBackend and inspect output.
    let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
    terminal
        .draw(|f| {
            state.render(
                f.area(),
                f,
                Theme { color: false },
                true,
                true,
                &[],
                &models,
                &mut files,
                &mut skills,
            );
        })
        .unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("+worktree main→feat/alt-tui"), "{screen}");
    assert!(screen.contains("GPT-6 Luna (high)"), "{screen}");
    assert!(screen.contains("Supervised"), "{screen}");
    assert!(screen.contains("Plan"), "{screen}");

    // Type prompt and submit CreateThread carrying all configured options.
    for ch in "Build alt-screen TUI".chars() {
        state.handle_key(
            key(KeyCode::Char(ch)),
            true,
            "",
            false,
            &[],
            &mut files,
            &mut skills,
        );
    }
    let submitted = state.handle_key(
        key(KeyCode::Enter),
        true,
        "",
        false,
        &[],
        &mut files,
        &mut skills,
    );
    match submitted {
        ComposerAction::CreateThread { prompt, options } => {
            assert_eq!(prompt, "Build alt-screen TUI");
            assert_eq!(options.runtime_mode, RuntimeMode::ApprovalRequired);
            assert_eq!(options.interaction_mode, InteractionMode::Plan);
            assert_eq!(
                options.workspace,
                WorkspaceTarget::NewWorktree {
                    base_ref: "main".into(),
                    branch_name: Some("feat/alt-tui".into()),
                }
            );
            assert_eq!(
                options
                    .model
                    .as_ref()
                    .and_then(|m| m.options.get("reasoningEffort"))
                    .map(String::as_str),
                Some("high")
            );
        }
        other => panic!("unexpected action: {other:?}"),
    }
}

#[test]
fn queued_follow_up_chips_support_edit_cancel_and_resume_while_preserving_draft() {
    let mut state = ComposerState::new();
    state.set_draft("unsent draft");
    let queued = vec![
        QueuedMessage {
            id: "q1".into(),
            text: "first queued".into(),
            held: true,
        },
        QueuedMessage {
            id: "q2".into(),
            text: "second queued".into(),
            held: false,
        },
    ];
    let mut files = FileIndex::new(String::new());
    let mut skills = SkillIndex::from_skills(Vec::new());

    let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
    terminal
        .draw(|f| {
            state.render(
                f.area(),
                f,
                Theme { color: false },
                true,
                true,
                &queued,
                &[],
                &mut files,
                &mut skills,
            );
        })
        .unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("#1: \"first queued\" (held)"), "{screen}");
    assert!(screen.contains("[▶ Resume queue]"), "{screen}");

    // Focus queue chip 0 via Ctrl+Q, press Enter to edit, append " edited", submit -> restores draft!
    state.handle_key(
        key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    assert_eq!(state.focus, ComposerFocus::Queue(0));
    state.handle_key(
        key(KeyCode::Enter),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    assert_eq!(state.text(), "first queued");
    for ch in " v2".chars() {
        state.handle_key(
            key(KeyCode::Char(ch)),
            true,
            "",
            false,
            &queued,
            &mut files,
            &mut skills,
        );
    }
    let edit_action = state.handle_key(
        key(KeyCode::Enter),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    assert_eq!(
        edit_action,
        ComposerAction::SaveQueuedEdit {
            message_id: "q1".into(),
            text: "first queued v2".into(),
        }
    );
    assert_eq!(state.text(), "unsent draft");

    // Cancel chip 1 via Ctrl+Q -> Right -> x.
    state.handle_key(
        key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    state.handle_key(
        key(KeyCode::Right),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    let cancel_action = state.handle_key(
        key(KeyCode::Char('x')),
        true,
        "",
        false,
        &queued,
        &mut files,
        &mut skills,
    );
    assert_eq!(
        cancel_action,
        ComposerAction::CancelQueued {
            message_id: "q2".into(),
        }
    );

    // Resume held queue via Right -> Enter on [▶ Resume queue] after q2 is removed.
    let remaining_queued = &queued[..1];
    state.handle_key(
        key(KeyCode::Right),
        true,
        "",
        false,
        remaining_queued,
        &mut files,
        &mut skills,
    );
    let resume_action = state.handle_key(
        key(KeyCode::Enter),
        true,
        "",
        false,
        remaining_queued,
        &mut files,
        &mut skills,
    );
    assert_eq!(resume_action, ComposerAction::ResumeQueue);
}

#[test]
fn composer_completions_multiline_and_history_preserve_draft() {
    let dir = std::env::temp_dir().join(format!("penguins_comp_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(dir.join("src"));
    std::fs::write(dir.join("src/alpha.rs"), "fn main() {}").unwrap();
    let root = dir.to_string_lossy().into_owned();

    let mut files = FileIndex::new(root.clone());
    let mut skills = SkillIndex::from_skills(vec![Skill {
        name: "review".into(),
        description: "Review PR".into(),
        scope: "repo".into(),
        path: "SKILL.md".into(),
    }]);

    let mut state = ComposerState::new();
    // @file completion
    for ch in "check @alp".chars() {
        state.handle_key(
            key(KeyCode::Char(ch)),
            true,
            &root,
            false,
            &[],
            &mut files,
            &mut skills,
        );
    }
    state.handle_key(
        key(KeyCode::Tab),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.text(), "check @src/alpha.rs ");

    // $skill completion
    for ch in "$rev".chars() {
        state.handle_key(
            key(KeyCode::Char(ch)),
            true,
            &root,
            false,
            &[],
            &mut files,
            &mut skills,
        );
    }
    state.handle_key(
        key(KeyCode::Tab),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.text(), "check @src/alpha.rs $review ");

    // Shift+Enter / Ctrl+J newline
    state.handle_key(
        key_mod(KeyCode::Enter, KeyModifiers::SHIFT),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    state.handle_key(
        key_mod(KeyCode::Char('j'), KeyModifiers::CONTROL),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.text(), "check @src/alpha.rs $review \n\n");

    // Submit adds to history; Up/Down preserves unsent draft.
    let submitted = state.handle_key(
        key(KeyCode::Enter),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert!(matches!(submitted, ComposerAction::SubmitPrompt(_)));

    for ch in "wip".chars() {
        state.handle_key(
            key(KeyCode::Char(ch)),
            true,
            &root,
            false,
            &[],
            &mut files,
            &mut skills,
        );
    }
    state.handle_key(
        key(KeyCode::Up),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert!(state.text().contains("@src/alpha.rs"));
    state.handle_key(
        key(KeyCode::Down),
        true,
        &root,
        false,
        &[],
        &mut files,
        &mut skills,
    );
    assert_eq!(state.text(), "wip");

    let _ = std::fs::remove_dir_all(&dir);
}
