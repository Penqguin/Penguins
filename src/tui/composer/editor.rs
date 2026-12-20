use super::completion::CompletionPopup;
use super::{
    Composer, ComposerAction, ComposerFocus, ComposerState, NewThreadOptions, PillHitboxes,
};
use crate::commands::{self, Definition, Intent};
use crate::files::{FileIndex, relative_path};
use crate::protocol::{QueuedMessage, WorkspaceTarget};
use crate::skills::SkillIndex;
use crate::terminal_text;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use std::time::{Duration, Instant};

const MAX_EDITOR_ROWS: u16 = 6;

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

    pub(super) fn complete_command(&mut self, entry: &Definition) {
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

impl ComposerState {
    /// Returns the raw editor text to restore for a submitted prompt (preserving escaped
    /// prefixes like `//new` both in-session and across restarts).
    pub fn restorable_draft_text(&self, fallback: &str) -> String {
        self.last_submitted_raw.clone().unwrap_or_else(|| {
            let trimmed = fallback.trim_start();
            if trimmed.starts_with('/') {
                let leading = &fallback[..fallback.len() - trimmed.len()];
                format!("{leading}/{trimmed}")
            } else {
                fallback.to_owned()
            }
        })
    }

    /// Restores the exact raw editor text from the most recent prompt submission (preserving
    /// escaped prefixes like `//new`) or falls back to `fallback` (re-escaping leading `/`
    /// across restarts so literal prompts do not execute as slash commands).
    pub fn restore_last_draft(&mut self, fallback: &str) {
        let raw = self.restorable_draft_text(fallback);
        self.last_submitted_raw = None;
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

    pub(in crate::tui) fn load_persisted_draft(&mut self, draft: &str) {
        self.set_draft(draft);
        self.persisted_draft_baseline = draft.to_owned();
    }

    pub fn persisted_draft_baseline(&self) -> &str {
        &self.persisted_draft_baseline
    }

    pub fn set_persisted_draft_baseline(&mut self, val: &str) {
        self.persisted_draft_baseline = val.to_owned();
    }

    pub(in crate::tui) fn draft_for_target(&self) -> String {
        self.history
            .saved_draft
            .as_ref()
            .or(self.saved_draft_during_queue_edit.as_ref())
            .cloned()
            .unwrap_or_else(|| self.text())
    }

    pub(in crate::tui) fn reset_for_target(&mut self, draft: &str) {
        self.load_persisted_draft(draft);
        self.focus = ComposerFocus::Input;
        self.editing_queued_id = None;
        self.saved_draft_during_queue_edit = None;
        self.last_submitted_raw = None;
        self.ctrl_c_armed = None;
        self.pill_hitboxes = PillHitboxes::default();
        self.queue_hitboxes.clear();
        self.editor_area = Rect::default();
    }

    pub fn enter_new_thread_mode(&mut self, defaults: NewThreadOptions) {
        self.new_thread_mode = true;
        let is_side = defaults.is_side_chat;
        self.new_options = defaults;
        self.editing_queued_id = None;
        self.saved_draft_during_queue_edit = None;
        self.composer.set_placeholder(if is_side {
            "Start a Side chat… (Shift+Tab configures model/reasoning)"
        } else {
            "Start a new chat… (Shift+Tab configures selectors)"
        });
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

        // Global composer shortcuts (navigation chords are matched via CompiledShortcuts).
        if ctrl {
            match key.code {
                KeyCode::Char('p') => return ComposerAction::OpenPalette,
                KeyCode::Char('o') if project_open => return ComposerAction::OpenActivity,
                KeyCode::Char('q') if !queued.is_empty() => {
                    self.focus = ComposerFocus::Queue(0);
                    return ComposerAction::None;
                }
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

    fn reset_to_current_checkout(&mut self) {
        if matches!(
            self.new_options.workspace,
            WorkspaceTarget::NewWorktree { .. }
        ) {
            self.new_options.branch = None;
        }
        self.new_options.workspace = WorkspaceTarget::CurrentCheckout;
    }

    fn handle_pills_key(&mut self, key: KeyEvent, idx: usize) -> ComposerAction {
        const PILL_COUNT: usize = 7;
        match key.code {
            KeyCode::Esc | KeyCode::Down | KeyCode::Tab => {
                self.focus = ComposerFocus::Input;
                ComposerAction::None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = ComposerFocus::Pills(if idx == 0 { PILL_COUNT - 1 } else { idx - 1 });
                ComposerAction::None
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.focus = ComposerFocus::Pills((idx + 1) % PILL_COUNT);
                ComposerAction::None
            }
            KeyCode::Backspace | KeyCode::Char('c')
                if idx == 0 && !self.new_options.is_side_chat =>
            {
                self.reset_to_current_checkout();
                ComposerAction::None
            }
            KeyCode::Enter | KeyCode::Char(' ') => match idx {
                0 if !self.new_options.is_side_chat => ComposerAction::OpenWorktreePicker,
                1 => ComposerAction::OpenModelPicker,
                2 => {
                    self.new_options.runtime_mode = self.new_options.runtime_mode.next();
                    ComposerAction::None
                }
                3 => {
                    self.new_options.interaction_mode = self.new_options.interaction_mode.toggle();
                    ComposerAction::None
                }
                4 if !self.new_options.is_side_chat => ComposerAction::OpenProjectPicker,
                5 => ComposerAction::CycleReasoning,
                6 if !self.new_options.is_side_chat => ComposerAction::OpenBranchPicker,
                _ => ComposerAction::None,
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
            if !self.new_options.is_side_chat
                && rect_contains(self.pill_hitboxes.checkout_half, col, row)
            {
                self.reset_to_current_checkout();
                self.focus = ComposerFocus::Pills(0);
                return ComposerAction::None;
            }
            if !self.new_options.is_side_chat
                && rect_contains(self.pill_hitboxes.worktree_half, col, row)
            {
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
            if !self.new_options.is_side_chat && rect_contains(self.pill_hitboxes.project, col, row)
            {
                self.focus = ComposerFocus::Pills(4);
                return ComposerAction::OpenProjectPicker;
            }
            if rect_contains(self.pill_hitboxes.reasoning, col, row) {
                self.focus = ComposerFocus::Pills(5);
                return ComposerAction::CycleReasoning;
            }
            if !self.new_options.is_side_chat && rect_contains(self.pill_hitboxes.branch, col, row)
            {
                self.focus = ComposerFocus::Pills(6);
                return ComposerAction::OpenBranchPicker;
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
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}
