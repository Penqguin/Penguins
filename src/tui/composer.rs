//! Alt-screen Composer widget, fast-path `/new` option pills, and queued follow-up chips.
//!
//! # Contracts & UX Guarantees
//! - Preserves the user's unsent Draft across thread switches, modal prompts, and
//!   deferred approval/question cards (`CONTEXT.md`).
//! - Supports `/` slash-command completions, `$` skill mentions (excluding currency tokens
//!   like `$50`), `@` workspace file fuzzy completions, prompt history (`↑`/`↓` restoring
//!   the unsent Draft on return), and multiline input (`Shift+Enter`, `Alt+Enter`, `Ctrl+J`).
//! - In new-thread mode, renders compact toggleable pills (`[checkout | +worktree <base>]`,
//!   `[model + options]`, `[Supervised | Auto-accept | Full access]`, `[Default | Plan]`).
//! - Renders queued follow-up chips above the input with edit, cancel, and resume actions.

use crate::commands::Command;
use crate::keybindings::ShortcutsConfig;
use crate::protocol::{InteractionMode, ModelSelection, RuntimeMode, WorkspaceTarget};
use ratatui::layout::Rect;
use ratatui_textarea::TextArea;
use std::time::Instant;

mod completion;
mod editor;
mod view;

pub use editor::PromptHistory;

pub struct Composer(TextArea<'static>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewThreadOptions {
    pub workspace: WorkspaceTarget,
    pub branch: Option<String>,
    pub project_label: Option<String>,
    pub is_side_chat: bool,
    pub model: Option<ModelSelection>,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerFocus {
    Input,
    Pills(usize),
    Queue(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    None,
    SubmitPrompt(String),
    CreateThread {
        prompt: String,
        options: NewThreadOptions,
    },
    SlashCommand {
        command: Command,
        argument: String,
    },
    UnknownCommand(String),
    OpenWorktreePicker,
    OpenBranchPicker,
    OpenProjectPicker,
    OpenModelPicker,
    CycleReasoning,
    CycleRuntimeMode,
    ToggleInteractionMode,
    SaveQueuedEdit {
        message_id: String,
        text: String,
    },
    CancelQueued {
        message_id: String,
    },
    ResumeQueue,
    OpenThreads,
    OpenActivity,
    OpenPalette,
    InterruptTurn,
    FocusTranscript,
    Notice(String),
    Quit,
}

#[derive(Clone, Copy, Default)]
struct PillHitboxes {
    checkout_half: Rect,
    worktree_half: Rect,
    model: Rect,
    runtime: Rect,
    interaction: Rect,
    project: Rect,
    reasoning: Rect,
    branch: Rect,
}

#[derive(Clone, Debug)]
struct QueueChipHitbox {
    area: Rect,
    cancel_area: Rect,
    message_id: Option<String>,
    is_resume: bool,
}

pub struct ComposerState {
    pub composer: Composer,
    pub history: PromptHistory,
    pub new_thread_mode: bool,
    pub new_options: NewThreadOptions,
    pub focus: ComposerFocus,
    pub editing_queued_id: Option<String>,
    pub shortcuts: ShortcutsConfig,
    saved_draft_during_queue_edit: Option<String>,
    popup_selection: usize,
    popup_dismissed: bool,
    ctrl_c_armed: Option<Instant>,
    pill_hitboxes: PillHitboxes,
    queue_hitboxes: Vec<QueueChipHitbox>,
    editor_area: Rect,
    last_submitted_raw: Option<String>,
    persisted_draft_baseline: String,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposerState {
    pub fn new() -> Self {
        Self {
            composer: Composer::default(),
            history: PromptHistory::default(),
            new_thread_mode: false,
            new_options: NewThreadOptions::default(),
            focus: ComposerFocus::Input,
            editing_queued_id: None,
            shortcuts: ShortcutsConfig::default(),
            saved_draft_during_queue_edit: None,
            popup_selection: 0,
            popup_dismissed: false,
            ctrl_c_armed: None,
            pill_hitboxes: PillHitboxes::default(),
            queue_hitboxes: Vec::new(),
            editor_area: Rect::default(),
            last_submitted_raw: None,
            persisted_draft_baseline: String::new(),
        }
    }
}
