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

use crate::commands::{self, Command, Definition, Intent};
use crate::files::FileIndex;
use crate::files::relative_path;
use crate::models::format_model_selection;
use crate::protocol::{
    InteractionMode, ModelCatalogEntry, ModelSelection, QueuedMessage, RuntimeMode, WorkspaceTarget,
};
use crate::skills::{Skill, SkillIndex};
use crate::theme::{Theme, display_width, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use std::time::{Duration, Instant};

const MAX_EDITOR_ROWS: u16 = 6;
const MAX_POPUP_ROWS: usize = 6;

pub struct Composer(TextArea<'static>);

impl Default for Composer {
    fn default() -> Self {
        Self::new("")
    }
}

impl Composer {
    pub fn new(initial: &str) -> Self {
        let mut area = TextArea::default();
        area.set_wrap_mode(WrapMode::Word);
        area.set_cursor_line_style(Style::default());
        area.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        area.set_tab_length(4);
        area.set_placeholder_text("Ask Penguins anything… (/ commands, $ skills, @ files)");
        area.set_placeholder_style(Style::default().add_modifier(Modifier::DIM));
        if !initial.is_empty() {
            area.insert_str(initial);
            area.move_cursor(CursorMove::Bottom);
            area.move_cursor(CursorMove::End);
        }
        Self(area)
    }

    pub fn set_placeholder(&mut self, placeholder: &str) {
        self.0.set_placeholder_text(placeholder);
    }

    pub fn set_text(&mut self, text: &str) {
        let placeholder = self.0.placeholder_text().to_owned();
        *self = Self::new(text);
        if !placeholder.is_empty() {
            self.0.set_placeholder_text(placeholder);
        }
    }

    pub fn text(&self) -> String {
        self.0.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.0.lines().len()
    }

    pub fn visual_lines(&self, editor_width: u16) -> u16 {
        let w = editor_width.max(8) as usize;
        let count: usize = self
            .0
            .lines()
            .iter()
            .map(|line| {
                if line.is_empty() {
                    1
                } else {
                    textwrap::wrap(line, w).len().max(1)
                }
            })
            .sum();
        (count as u16).clamp(1, MAX_EDITOR_ROWS)
    }

    pub fn command_query(&self) -> Option<&str> {
        let [line] = self.0.lines() else {
            return None;
        };
        (self.0.cursor().1 == line.chars().count()).then_some(line)
    }

    pub fn at_mention_query(&self) -> Option<(usize, usize, String)> {
        let DataCursor(row, col) = self.0.cursor();
        let line = self.0.lines().get(row)?;
        let byte_end = line
            .char_indices()
            .nth(col)
            .map_or(line.len(), |(idx, _)| idx);
        let prefix = &line[..byte_end];
        let at_byte = prefix.rfind('@')?;
        let prev = prefix[..at_byte].chars().next_back();
        if prev.is_some_and(|ch| !ch.is_whitespace()) {
            return None;
        }
        let query = &prefix[at_byte + 1..];
        if query.chars().any(char::is_whitespace) {
            return None;
        }
        let start_col = prefix[..at_byte].chars().count();
        Some((start_col, col, query.to_owned()))
    }

    pub fn dollar_skill_query(&self) -> Option<(usize, usize, String)> {
        let DataCursor(row, col) = self.0.cursor();
        let line = self.0.lines().get(row)?;
        let byte_end = line
            .char_indices()
            .nth(col)
            .map_or(line.len(), |(idx, _)| idx);
        let prefix = &line[..byte_end];
        let dollar_byte = prefix.rfind('$')?;
        let prev = prefix[..dollar_byte].chars().next_back();
        if prev.is_some_and(|ch| !ch.is_whitespace()) {
            return None;
        }
        let query = &prefix[dollar_byte + 1..];
        if !query
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-'))
        {
            return None;
        }
        if !query.is_empty()
            && query.chars().next().is_some_and(|c| c.is_ascii_digit())
            && !query.chars().any(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
        let start_col = prefix[..dollar_byte].chars().count();
        Some((start_col, col, query.to_owned()))
    }

    fn complete_command(&mut self, entry: &Definition) {
        let line = &self.0.lines()[0];
        let leading = &line[..line.len() - line.trim_start().len()];
        let space = if entry.has_argument() { " " } else { "" };
        self.set_text(&format!("{leading}{}{space}", entry.name));
    }

    pub fn insert_at_mention(&mut self, start_col: usize, end_col: usize, path: &str) {
        let DataCursor(row, _) = self.0.cursor();
        self.0
            .move_cursor(CursorMove::Jump(row as u16, start_col as u16));
        self.0.delete_str(end_col.saturating_sub(start_col));
        self.0.insert_str(format!("@{path} "));
    }

    pub fn insert_skill(&mut self, start_col: usize, end_col: usize, name: &str) {
        let DataCursor(row, _) = self.0.cursor();
        self.0
            .move_cursor(CursorMove::Jump(row as u16, start_col as u16));
        self.0.delete_str(end_col.saturating_sub(start_col));
        self.0.insert_str(format!("${name} "));
    }

    pub fn append_skill(&mut self, name: &str) {
        self.0.move_cursor(CursorMove::Bottom);
        self.0.move_cursor(CursorMove::End);
        if !self.is_empty() && !self.text().ends_with(char::is_whitespace) {
            self.0.insert_char(' ');
        }
        self.0.insert_str(format!("${name} "));
    }

    pub fn insert_paste(&mut self, pasted: &str) {
        let normalized = terminal_text(&pasted.replace("\r\n", "\n").replace('\r', "\n"));
        self.0.insert_str(normalized);
    }

    pub fn input_key(&mut self, key: KeyEvent) {
        self.0.input(key);
    }

    pub fn insert_newline(&mut self) {
        self.0.insert_newline();
    }
}

#[derive(Default)]
pub struct PromptHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
    saved_draft: Option<String>,
}

impl PromptHistory {
    pub fn push(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.reset();
            return;
        }
        if self.entries.last().map(String::as_str) != Some(text) {
            self.entries.push(text.to_owned());
        }
        self.reset();
    }

    pub fn reset(&mut self) {
        self.cursor = None;
        self.saved_draft = None;
    }

    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    pub fn up(&mut self, composer: &mut Composer) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let next = match self.cursor {
            None => {
                self.saved_draft = Some(composer.text());
                self.entries.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.cursor = Some(next);
        composer.set_text(&self.entries[next]);
        true
    }

    pub fn down(&mut self, composer: &mut Composer) -> bool {
        let Some(idx) = self.cursor else {
            return false;
        };
        if idx + 1 < self.entries.len() {
            let next = idx + 1;
            self.cursor = Some(next);
            composer.set_text(&self.entries[next]);
        } else {
            self.cursor = None;
            let draft = self.saved_draft.take().unwrap_or_default();
            composer.set_text(&draft);
        }
        true
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewThreadOptions {
    pub workspace: WorkspaceTarget,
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
    OpenModelPicker,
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

enum CompletionPopup {
    None,
    Commands {
        entries: Vec<&'static Definition>,
        selected: usize,
    },
    Files {
        start_col: usize,
        end_col: usize,
        paths: Vec<String>,
        selected: usize,
    },
    Skills {
        start_col: usize,
        end_col: usize,
        skills: Vec<Skill>,
        selected: usize,
    },
}

impl CompletionPopup {
    fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Commands { entries, .. } => entries.len(),
            Self::Files { paths, .. } => paths.len(),
            Self::Skills { skills, .. } => skills.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn row_count(&self) -> usize {
        self.len().min(MAX_POPUP_ROWS)
    }

    fn selected_idx(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Commands { selected, .. }
            | Self::Files { selected, .. }
            | Self::Skills { selected, .. } => *selected,
        }
    }

    fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let count = area.height as usize;
        if count == 0 || area.width == 0 || self.is_empty() {
            return;
        }
        let sel = self.selected_idx();
        let start = sel.saturating_sub(count.saturating_sub(1));
        let w = area.width as usize;

        let lines: Vec<Line<'static>> = match self {
            Self::None => Vec::new(),
            Self::Commands { entries, selected } => entries
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, entry)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let usage = entry.usage();
                    if active {
                        let text = format!("{marker}{usage:<18} {}", entry.help);
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        let cmd_col = format!("{usage:<18}");
                        let help_max = w.saturating_sub(display_width(&cmd_col) + 3);
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(cmd_col, theme.accent()),
                            Span::raw(" "),
                            Span::styled(truncate_to_width(entry.help, help_max), theme.dim()),
                        ])
                    }
                })
                .collect(),
            Self::Files {
                paths, selected, ..
            } => paths
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, path)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let text = format!("{marker}{path}");
                    if active {
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(
                                truncate_to_width(path, w.saturating_sub(2)),
                                theme.accent(),
                            ),
                        ])
                    }
                })
                .collect(),
            Self::Skills {
                skills, selected, ..
            } => skills
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, skill)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let tag = if skill.scope == "repo" { " [repo]" } else { "" };
                    let name_col = format!("${}{tag}", skill.name);
                    if active {
                        let text = if skill.description.is_empty() {
                            format!("{marker}{name_col}")
                        } else {
                            format!("{marker}{name_col:<22} {}", skill.description)
                        };
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        let padded = format!("{name_col:<22}");
                        let desc_max = w.saturating_sub(display_width(&padded) + 3);
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(padded, theme.accent()),
                            Span::raw(" "),
                            Span::styled(
                                truncate_to_width(&skill.description, desc_max),
                                theme.dim(),
                            ),
                        ])
                    }
                })
                .collect(),
        };

        frame.render_widget(Paragraph::new(lines), area);
    }
}

#[derive(Clone, Copy, Default)]
struct PillHitboxes {
    checkout_half: Rect,
    worktree_half: Rect,
    model: Rect,
    runtime: Rect,
    interaction: Rect,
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
    saved_draft_during_queue_edit: Option<String>,
    popup_selection: usize,
    popup_dismissed: bool,
    ctrl_c_armed: Option<Instant>,
    pill_hitboxes: PillHitboxes,
    queue_hitboxes: Vec<QueueChipHitbox>,
    editor_area: Rect,
    last_submitted_raw: Option<String>,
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
            saved_draft_during_queue_edit: None,
            popup_selection: 0,
            popup_dismissed: false,
            ctrl_c_armed: None,
            pill_hitboxes: PillHitboxes::default(),
            queue_hitboxes: Vec::new(),
            editor_area: Rect::default(),
            last_submitted_raw: None,
        }
    }

    /// Restores the exact raw editor text from the most recent prompt submission (preserving
    /// escaped prefixes like `//new`) or falls back to `fallback` if unavailable.
    pub fn restore_last_draft(&mut self, fallback: &str) {
        let raw = self
            .last_submitted_raw
            .take()
            .unwrap_or_else(|| fallback.to_owned());
        self.composer.set_text(&raw);
    }

    pub fn text(&self) -> String {
        self.composer.text()
    }

    pub fn set_draft(&mut self, draft: &str) {
        self.composer.set_text(draft);
        self.history.reset();
        self.popup_selection = 0;
        self.popup_dismissed = false;
    }

    pub fn enter_new_thread_mode(&mut self, defaults: NewThreadOptions) {
        self.new_thread_mode = true;
        self.new_options = defaults;
        self.editing_queued_id = None;
        self.saved_draft_during_queue_edit = None;
        self.composer
            .set_placeholder("Start a new thread… (Shift+Tab configures pills)");
    }

    pub fn exit_new_thread_mode(&mut self) {
        self.new_thread_mode = false;
        if matches!(self.focus, ComposerFocus::Pills(_)) {
            self.focus = ComposerFocus::Input;
        }
        self.composer
            .set_placeholder("Ask Penguins anything… (/ commands, $ skills, @ files)");
    }

    pub fn start_editing_queued(&mut self, msg: &QueuedMessage) {
        if self.editing_queued_id.is_none() {
            self.saved_draft_during_queue_edit = Some(self.composer.text());
        }
        self.editing_queued_id = Some(msg.id.clone());
        self.composer.set_text(&msg.text);
        self.focus = ComposerFocus::Input;
    }

    pub fn cancel_editing_queued(&mut self) {
        if self.editing_queued_id.take().is_some() {
            let draft = self
                .saved_draft_during_queue_edit
                .take()
                .unwrap_or_default();
            self.composer.set_text(&draft);
        }
    }

    pub fn desired_height(
        &self,
        width: u16,
        project_open: bool,
        project_root: &str,
        queued: &[QueuedMessage],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> u16 {
        let popup = self.build_popup(project_open, files, skills);
        let queue_h = u16::from(!queued.is_empty());
        let pills_h = u16::from(self.new_thread_mode);
        let edit_banner_h = u16::from(self.editing_queued_id.is_some());
        let editor_h = self.composer.visual_lines(width.saturating_sub(4));
        let _ = project_root;
        // queue + edit_banner + border (2) + editor_h + pills + popup + hint (1)
        queue_h + edit_banner_h + 2 + editor_h + pills_h + popup.row_count() as u16 + 1
    }

    fn build_popup(
        &self,
        project_open: bool,
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> CompletionPopup {
        if self.popup_dismissed || !matches!(self.focus, ComposerFocus::Input) {
            return CompletionPopup::None;
        }
        if let Some(query) = self.composer.command_query() {
            let entries = commands::matching(query, project_open);
            if !entries.is_empty() {
                let selected = self.popup_selection.min(entries.len().saturating_sub(1));
                return CompletionPopup::Commands { entries, selected };
            }
        }
        if project_open
            && let Some((start_col, end_col, query)) = self.composer.dollar_skill_query()
        {
            let matched = skills.matches(&query);
            if !matched.is_empty() {
                let selected = self.popup_selection.min(matched.len().saturating_sub(1));
                return CompletionPopup::Skills {
                    start_col,
                    end_col,
                    skills: matched,
                    selected,
                };
            }
        }
        if project_open && let Some((start_col, end_col, query)) = self.composer.at_mention_query()
        {
            let paths = files.matches(&query, 32);
            if !paths.is_empty() {
                let selected = self.popup_selection.min(paths.len().saturating_sub(1));
                return CompletionPopup::Files {
                    start_col,
                    end_col,
                    paths,
                    selected,
                };
            }
        }
        CompletionPopup::None
    }

    pub fn handle_paste(&mut self, pasted: &str) {
        self.focus = ComposerFocus::Input;
        self.composer.insert_paste(pasted);
        self.history.reset();
        self.popup_selection = 0;
        self.popup_dismissed = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        project_open: bool,
        project_root: &str,
        running: bool,
        queued: &[QueuedMessage],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> ComposerAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt_or_shift = alt || shift;

        if !(ctrl && key.code == KeyCode::Char('c')) {
            self.ctrl_c_armed = None;
        }
        if let Some(armed_at) = self.ctrl_c_armed
            && armed_at.elapsed() >= Duration::from_secs(2)
        {
            self.ctrl_c_armed = None;
        }

        // Global composer shortcuts
        if ctrl {
            match key.code {
                KeyCode::Char('p') => return ComposerAction::OpenPalette,
                KeyCode::Char('t') if project_open => return ComposerAction::OpenThreads,
                KeyCode::Char('o') if project_open => return ComposerAction::OpenActivity,
                KeyCode::Char('q') if !queued.is_empty() => {
                    self.focus = ComposerFocus::Queue(0);
                    return ComposerAction::None;
                }
                KeyCode::Char('g') => return ComposerAction::FocusTranscript,
                KeyCode::Char('d') if self.composer.is_empty() => return ComposerAction::Quit,
                KeyCode::Char('j') => {
                    self.focus = ComposerFocus::Input;
                    self.composer.insert_newline();
                    self.history.reset();
                    return ComposerAction::None;
                }
                _ => {}
            }
        }

        if alt {
            match key.code {
                KeyCode::Up => return ComposerAction::FocusTranscript,
                KeyCode::Char('w') if self.new_thread_mode => {
                    return ComposerAction::OpenWorktreePicker;
                }
                KeyCode::Char('m') => return ComposerAction::OpenModelPicker,
                KeyCode::Char('r') => {
                    if self.new_thread_mode {
                        self.new_options.runtime_mode = self.new_options.runtime_mode.next();
                        return ComposerAction::None;
                    }
                    return ComposerAction::CycleRuntimeMode;
                }
                KeyCode::Char('i') => {
                    if self.new_thread_mode {
                        self.new_options.interaction_mode =
                            self.new_options.interaction_mode.toggle();
                        return ComposerAction::None;
                    }
                    return ComposerAction::ToggleInteractionMode;
                }
                _ => {}
            }
        }

        // Focus switching via BackTab (Shift+Tab)
        if key.code == KeyCode::BackTab {
            self.focus = match self.focus {
                ComposerFocus::Input => {
                    if self.new_thread_mode {
                        ComposerFocus::Pills(0)
                    } else if !queued.is_empty() {
                        ComposerFocus::Queue(0)
                    } else {
                        ComposerFocus::Input
                    }
                }
                ComposerFocus::Pills(_) => {
                    if !queued.is_empty() {
                        ComposerFocus::Queue(0)
                    } else {
                        ComposerFocus::Input
                    }
                }
                ComposerFocus::Queue(_) => ComposerFocus::Input,
            };
            return ComposerAction::None;
        }

        match self.focus {
            ComposerFocus::Pills(idx) => self.handle_pills_key(key, idx),
            ComposerFocus::Queue(idx) => self.handle_queue_key(key, idx, queued),
            ComposerFocus::Input => self.handle_input_key(
                key,
                alt_or_shift,
                ctrl,
                project_open,
                project_root,
                running,
                files,
                skills,
            ),
        }
    }

    fn handle_pills_key(&mut self, key: KeyEvent, idx: usize) -> ComposerAction {
        match key.code {
            KeyCode::Esc | KeyCode::Down | KeyCode::Tab => {
                self.focus = ComposerFocus::Input;
                ComposerAction::None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = ComposerFocus::Pills(if idx == 0 { 3 } else { idx - 1 });
                ComposerAction::None
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.focus = ComposerFocus::Pills((idx + 1) % 4);
                ComposerAction::None
            }
            KeyCode::Backspace | KeyCode::Char('c') if idx == 0 => {
                self.new_options.workspace = WorkspaceTarget::CurrentCheckout;
                ComposerAction::None
            }
            KeyCode::Enter | KeyCode::Char(' ') => match idx {
                0 => ComposerAction::OpenWorktreePicker,
                1 => ComposerAction::OpenModelPicker,
                2 => {
                    self.new_options.runtime_mode = self.new_options.runtime_mode.next();
                    ComposerAction::None
                }
                _ => {
                    self.new_options.interaction_mode = self.new_options.interaction_mode.toggle();
                    ComposerAction::None
                }
            },
            _ => ComposerAction::None,
        }
    }

    fn handle_queue_key(
        &mut self,
        key: KeyEvent,
        idx: usize,
        queued: &[QueuedMessage],
    ) -> ComposerAction {
        if queued.is_empty() {
            self.focus = ComposerFocus::Input;
            return ComposerAction::None;
        }
        let has_held = queued.iter().any(|q| q.held);
        let slot_count = queued.len() + usize::from(has_held);
        let cur = idx.min(slot_count.saturating_sub(1));

        match key.code {
            KeyCode::Esc | KeyCode::Down | KeyCode::Tab => {
                self.focus = ComposerFocus::Input;
                ComposerAction::None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let next = if cur == 0 { slot_count - 1 } else { cur - 1 };
                self.focus = ComposerFocus::Queue(next);
                ComposerAction::None
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.focus = ComposerFocus::Queue((cur + 1) % slot_count);
                ComposerAction::None
            }
            KeyCode::Enter | KeyCode::Char('e') => {
                if cur < queued.len() {
                    self.start_editing_queued(&queued[cur]);
                    ComposerAction::None
                } else {
                    self.focus = ComposerFocus::Input;
                    ComposerAction::ResumeQueue
                }
            }
            KeyCode::Char('x') | KeyCode::Delete | KeyCode::Backspace if cur < queued.len() => {
                let id = queued[cur].id.clone();
                if queued.len() <= 1 {
                    self.focus = ComposerFocus::Input;
                } else {
                    self.focus = ComposerFocus::Queue(cur.min(queued.len() - 2));
                }
                ComposerAction::CancelQueued { message_id: id }
            }
            KeyCode::Char('r') if has_held => {
                self.focus = ComposerFocus::Input;
                ComposerAction::ResumeQueue
            }
            _ => ComposerAction::None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_input_key(
        &mut self,
        key: KeyEvent,
        alt_or_shift: bool,
        ctrl: bool,
        project_open: bool,
        project_root: &str,
        running: bool,
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> ComposerAction {
        let popup = self.build_popup(project_open, files, skills);

        match key.code {
            KeyCode::Enter if alt_or_shift => {
                self.composer.insert_newline();
                self.history.reset();
                ComposerAction::None
            }
            KeyCode::Tab => match &popup {
                CompletionPopup::Commands { entries, selected } if !entries.is_empty() => {
                    self.composer.complete_command(entries[*selected]);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                CompletionPopup::Files {
                    start_col,
                    end_col,
                    paths,
                    selected,
                } if !paths.is_empty() => {
                    let rel = relative_path(&paths[*selected], project_root);
                    self.composer.insert_at_mention(*start_col, *end_col, &rel);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                CompletionPopup::Skills {
                    start_col,
                    end_col,
                    skills,
                    selected,
                } if !skills.is_empty() => {
                    self.composer
                        .insert_skill(*start_col, *end_col, &skills[*selected].name);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                _ => ComposerAction::None,
            },
            KeyCode::Enter => match &popup {
                CompletionPopup::Commands { entries, selected } if !entries.is_empty() => {
                    let entry = entries[*selected];
                    if entry.runs_immediately() {
                        self.history.reset();
                        self.composer.set_text("");
                        self.popup_selection = 0;
                        self.popup_dismissed = false;
                        return ComposerAction::SlashCommand {
                            command: entry.command,
                            argument: String::new(),
                        };
                    }
                    self.composer.complete_command(entry);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                CompletionPopup::Files {
                    start_col,
                    end_col,
                    paths,
                    selected,
                } if !paths.is_empty() => {
                    let rel = relative_path(&paths[*selected], project_root);
                    self.composer.insert_at_mention(*start_col, *end_col, &rel);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                CompletionPopup::Skills {
                    start_col,
                    end_col,
                    skills,
                    selected,
                } if !skills.is_empty() => {
                    self.composer
                        .insert_skill(*start_col, *end_col, &skills[*selected].name);
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                }
                _ => self.submit_current(project_open),
            },
            KeyCode::Up if !popup.is_empty() => {
                let len = popup.len();
                self.popup_selection = if self.popup_selection == 0 {
                    len - 1
                } else {
                    self.popup_selection - 1
                };
                ComposerAction::None
            }
            KeyCode::Down if !popup.is_empty() => {
                self.popup_selection = (self.popup_selection + 1) % popup.len();
                ComposerAction::None
            }
            KeyCode::Up
                if !alt_or_shift
                    && !ctrl
                    && (self.composer.line_count() == 1 || self.history.is_browsing())
                    && self.history.up(&mut self.composer) =>
            {
                self.popup_selection = 0;
                self.popup_dismissed = true;
                ComposerAction::None
            }
            KeyCode::Down
                if !alt_or_shift
                    && !ctrl
                    && self.history.is_browsing()
                    && self.history.down(&mut self.composer) =>
            {
                self.popup_selection = 0;
                self.popup_dismissed = true;
                ComposerAction::None
            }
            KeyCode::Esc if !popup.is_empty() => {
                self.popup_selection = 0;
                self.popup_dismissed = true;
                ComposerAction::None
            }
            KeyCode::Esc if self.editing_queued_id.is_some() => {
                self.cancel_editing_queued();
                ComposerAction::Notice("Cancelled queued message edit".into())
            }
            KeyCode::Esc if running => ComposerAction::InterruptTurn,
            KeyCode::Char('c') if ctrl => {
                if !popup.is_empty() {
                    self.popup_selection = 0;
                    self.popup_dismissed = true;
                    ComposerAction::None
                } else if self.editing_queued_id.is_some() {
                    self.cancel_editing_queued();
                    ComposerAction::Notice("Cancelled queued message edit".into())
                } else if !self.composer.is_empty() {
                    self.composer.set_text("");
                    self.history.reset();
                    ComposerAction::Notice("Cleared input".into())
                } else if self.ctrl_c_armed.is_some() {
                    ComposerAction::Quit
                } else {
                    self.ctrl_c_armed = Some(Instant::now());
                    ComposerAction::Notice("Press Ctrl+C again to quit".into())
                }
            }
            _ => {
                self.composer.input_key(key);
                self.history.reset();
                self.popup_selection = 0;
                self.popup_dismissed = false;
                ComposerAction::None
            }
        }
    }

    fn submit_current(&mut self, project_open: bool) -> ComposerAction {
        let raw = self.composer.text();
        if let Some(message_id) = self.editing_queued_id.clone() {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                return ComposerAction::Notice("Queued message cannot be empty".into());
            }
            self.editing_queued_id = None;
            let draft = self
                .saved_draft_during_queue_edit
                .take()
                .unwrap_or_default();
            self.composer.set_text(&draft);
            return ComposerAction::SaveQueuedEdit {
                message_id,
                text: trimmed,
            };
        }

        if raw.trim().is_empty() {
            return ComposerAction::None;
        }

        let intent = commands::parse(&raw);
        if !intent.available(project_open) {
            return ComposerAction::Notice("Open or register a project first (/project).".into());
        }

        match intent {
            Intent::Command(def, arg) => {
                let arg = arg.to_owned();
                if !def.accepts(&arg) {
                    return ComposerAction::Notice(format!("Usage: {}", def.usage()));
                }
                self.composer.set_text("");
                self.history.reset();
                self.popup_selection = 0;
                self.popup_dismissed = false;
                ComposerAction::SlashCommand {
                    command: def.command,
                    argument: arg,
                }
            }
            Intent::Unknown => {
                let first = raw.split_whitespace().next().unwrap_or("/").to_owned();
                ComposerAction::UnknownCommand(first)
            }
            Intent::Prompt(prompt) => {
                let prompt = prompt.to_owned();
                self.last_submitted_raw = Some(raw.clone());
                self.history.push(&raw);
                self.composer.set_text("");
                self.popup_selection = 0;
                self.popup_dismissed = false;
                if self.new_thread_mode {
                    let options = self.new_options.clone();
                    ComposerAction::CreateThread { prompt, options }
                } else {
                    ComposerAction::SubmitPrompt(prompt)
                }
            }
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, queued: &[QueuedMessage]) -> ComposerAction {
        let MouseEventKind::Down(MouseButton::Left) = mouse.kind else {
            return ComposerAction::None;
        };
        let col = mouse.column;
        let row = mouse.row;

        if rect_contains(self.editor_area, col, row) {
            self.focus = ComposerFocus::Input;
            return ComposerAction::None;
        }

        if self.new_thread_mode {
            if rect_contains(self.pill_hitboxes.checkout_half, col, row) {
                self.new_options.workspace = WorkspaceTarget::CurrentCheckout;
                self.focus = ComposerFocus::Pills(0);
                return ComposerAction::None;
            }
            if rect_contains(self.pill_hitboxes.worktree_half, col, row) {
                self.focus = ComposerFocus::Pills(0);
                return ComposerAction::OpenWorktreePicker;
            }
            if rect_contains(self.pill_hitboxes.model, col, row) {
                self.focus = ComposerFocus::Pills(1);
                return ComposerAction::OpenModelPicker;
            }
            if rect_contains(self.pill_hitboxes.runtime, col, row) {
                self.focus = ComposerFocus::Pills(2);
                self.new_options.runtime_mode = self.new_options.runtime_mode.next();
                return ComposerAction::None;
            }
            if rect_contains(self.pill_hitboxes.interaction, col, row) {
                self.focus = ComposerFocus::Pills(3);
                self.new_options.interaction_mode = self.new_options.interaction_mode.toggle();
                return ComposerAction::None;
            }
        }

        for chip in &self.queue_hitboxes {
            if rect_contains(chip.cancel_area, col, row)
                && let Some(id) = &chip.message_id
            {
                return ComposerAction::CancelQueued {
                    message_id: id.clone(),
                };
            }
            if rect_contains(chip.area, col, row) {
                if chip.is_resume {
                    return ComposerAction::ResumeQueue;
                }
                if let Some(id) = &chip.message_id
                    && let Some(msg) = queued.iter().find(|q| &q.id == id)
                {
                    self.start_editing_queued(msg);
                    return ComposerAction::None;
                }
            }
        }

        ComposerAction::None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        focused: bool,
        project_open: bool,
        queued: &[QueuedMessage],
        models: &[ModelCatalogEntry],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let popup = self.build_popup(project_open, files, skills);
        let queue_h = u16::from(!queued.is_empty());
        let edit_h = u16::from(self.editing_queued_id.is_some());
        let pills_h = u16::from(self.new_thread_mode);
        let popup_h = popup.row_count() as u16;
        let hint_h = 1u16;

        let fixed_other = queue_h + edit_h + pills_h + popup_h + hint_h;
        let box_h = area
            .height
            .saturating_sub(fixed_other)
            .max(3.min(area.height));
        let [
            queue_area,
            edit_area,
            box_area,
            pills_area,
            popup_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(queue_h),
            Constraint::Length(edit_h),
            Constraint::Length(box_h),
            Constraint::Length(pills_h),
            Constraint::Length(popup_h),
            Constraint::Length(hint_h),
        ])
        .areas(area);

        if queue_h > 0 {
            self.render_queue_strip(queue_area, frame, theme, queued);
        } else {
            self.queue_hitboxes.clear();
        }

        if edit_h > 0 {
            let banner = Paragraph::new(Line::from(vec![
                Span::styled("Editing queued follow-up ", theme.warning_bold()),
                Span::styled("· Enter save · Esc cancel", theme.dim()),
            ]));
            frame.render_widget(banner, edit_area);
        }

        let border_style = if focused && matches!(self.focus, ComposerFocus::Input) {
            theme.accent()
        } else {
            theme.border()
        };
        let title = if self.new_thread_mode {
            " New Thread Composer "
        } else if self.editing_queued_id.is_some() {
            " Edit Queued Follow-up "
        } else {
            " Composer "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(Span::styled(title, theme.dim()));
        let editor_inner = block.inner(box_area);
        self.editor_area = box_area;
        frame.render_widget(block, box_area);
        if editor_inner.height > 0 && editor_inner.width > 0 {
            frame.render_widget(&self.composer.0, editor_inner);
        }

        if pills_h > 0 {
            self.render_pills(pills_area, frame, theme, models);
        } else {
            self.pill_hitboxes = PillHitboxes::default();
        }

        if popup_h > 0 {
            popup.render(popup_area, frame, theme);
        }

        let hint = if self.new_thread_mode {
            "Enter create thread · Shift+Tab pills · Alt+w worktree · Alt+m model · Ctrl+P palette"
        } else {
            "Enter send · Shift/Alt+Enter newline · / cmd · @ file · $ skill · PgUp scroll · Ctrl+P palette"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }

    fn render_queue_strip(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        queued: &[QueuedMessage],
    ) {
        self.queue_hitboxes.clear();
        let has_held = queued.iter().any(|q| q.held);
        let focused_idx = match self.focus {
            ComposerFocus::Queue(i) => Some(i),
            _ => None,
        };

        let mut spans: Vec<Span<'static>> = vec![Span::styled("Queued: ", theme.dim())];
        let mut x_cursor = area.x + display_width("Queued: ") as u16;
        let max_x = area.x + area.width;

        for (idx, msg) in queued.iter().enumerate() {
            if x_cursor >= max_x {
                break;
            }
            let preview = truncate_to_width(&one_line(&msg.text), 18);
            let held_tag = if msg.held { " (held)" } else { "" };
            let label = format!(" #{}: \"{preview}\"{held_tag} ", idx + 1);
            let cancel_label = "[×]";
            let chip_style = if focused_idx == Some(idx) {
                theme.selected()
            } else if msg.held {
                theme.warning()
            } else {
                theme.accent()
            };
            let label_w = display_width(&label) as u16;
            let cancel_w = display_width(cancel_label) as u16;

            let chip_rect = Rect::new(
                x_cursor,
                area.y,
                label_w.min(max_x.saturating_sub(x_cursor)),
                1,
            );
            let cancel_x = x_cursor.saturating_add(label_w);
            let cancel_rect = Rect::new(
                cancel_x,
                area.y,
                cancel_w.min(max_x.saturating_sub(cancel_x)),
                1,
            );

            self.queue_hitboxes.push(QueueChipHitbox {
                area: chip_rect,
                cancel_area: cancel_rect,
                message_id: Some(msg.id.clone()),
                is_resume: false,
            });

            spans.push(Span::styled(label, chip_style));
            spans.push(Span::styled(cancel_label, theme.error()));
            spans.push(Span::raw(" "));
            x_cursor = cancel_x.saturating_add(cancel_w).saturating_add(1);
        }

        if has_held && x_cursor < max_x {
            let resume_label = "[▶ Resume queue]";
            let w = display_width(resume_label) as u16;
            let rect = Rect::new(x_cursor, area.y, w.min(max_x.saturating_sub(x_cursor)), 1);
            let style = if focused_idx == Some(queued.len()) {
                theme.selected()
            } else {
                theme.success()
            };
            self.queue_hitboxes.push(QueueChipHitbox {
                area: rect,
                cancel_area: Rect::default(),
                message_id: None,
                is_resume: true,
            });
            spans.push(Span::styled(resume_label, style));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_pills(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        models: &[ModelCatalogEntry],
    ) {
        let focused_pill = match self.focus {
            ComposerFocus::Pills(i) => Some(i),
            _ => None,
        };

        let checkout_part = "checkout";
        let worktree_part = match &self.new_options.workspace {
            WorkspaceTarget::CurrentCheckout => "+worktree".to_owned(),
            WorkspaceTarget::NewWorktree {
                base_ref,
                branch_name: Some(name),
            } => format!("+worktree {base_ref}→{name}"),
            WorkspaceTarget::NewWorktree {
                base_ref,
                branch_name: None,
            } => format!("+worktree {base_ref}"),
        };

        let model_text = self
            .new_options
            .model
            .as_ref()
            .map(|sel| format_model_selection(sel, models))
            .unwrap_or_else(|| "default model".to_owned());
        let runtime_text = self.new_options.runtime_mode.label();
        let interaction_text = self.new_options.interaction_mode.label();

        let is_worktree = matches!(
            self.new_options.workspace,
            WorkspaceTarget::NewWorktree { .. }
        );
        let pill0_focused = focused_pill == Some(0);
        let checkout_style = if pill0_focused && !is_worktree {
            theme.selected()
        } else if !is_worktree {
            theme.accent_bold()
        } else {
            theme.dim()
        };
        let worktree_style = if pill0_focused && is_worktree {
            theme.selected()
        } else if is_worktree {
            theme.accent_bold()
        } else {
            theme.dim()
        };

        let pill1 = format!("[{model_text}]");
        let pill2 = format!("[{runtime_text}]");
        let pill3 = format!("[{interaction_text}]");

        let style_for = |idx: usize, active_style: Style| -> Style {
            if focused_pill == Some(idx) {
                theme.selected()
            } else {
                active_style
            }
        };

        let mut x = area.x;
        let max_x = area.x + area.width;
        let record_rect = |x: &mut u16, label: &str| -> Rect {
            let w = display_width(label) as u16;
            let rect = Rect::new(*x, area.y, w.min(max_x.saturating_sub(*x)), 1);
            *x = x.saturating_add(w);
            rect
        };

        // `[checkout | +worktree ...]`
        let open_bracket = "[";
        let sep = " | ";
        let close_bracket = "] ";
        let _ = record_rect(&mut x, open_bracket);
        self.pill_hitboxes.checkout_half = record_rect(&mut x, checkout_part);
        let _ = record_rect(&mut x, sep);
        self.pill_hitboxes.worktree_half = record_rect(&mut x, &worktree_part);
        let _ = record_rect(&mut x, close_bracket);
        self.pill_hitboxes.model = record_rect(&mut x, &pill1);
        x = x.saturating_add(1);
        self.pill_hitboxes.runtime = record_rect(&mut x, &pill2);
        x = x.saturating_add(1);
        self.pill_hitboxes.interaction = record_rect(&mut x, &pill3);

        let line = Line::from(vec![
            Span::styled(open_bracket, theme.border()),
            Span::styled(checkout_part, checkout_style),
            Span::styled(sep, theme.border()),
            Span::styled(worktree_part, worktree_style),
            Span::styled(close_bracket, theme.border()),
            Span::styled(pill1, style_for(1, theme.accent())),
            Span::raw(" "),
            Span::styled(pill2, style_for(2, theme.warning())),
            Span::raw(" "),
            Span::styled(pill3, style_for(3, theme.dim())),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}
