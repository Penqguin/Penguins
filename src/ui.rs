use crate::commands::{self, Definition};
use crate::files::FileIndex;
use crate::history::relative_path;
use crate::models::ContextUsage;
use crate::one_line;
use crate::overlay::{Overlay, OverlayOutcome, OverlayResult};
use crate::skills::{Skill, SkillIndex};
use crate::theme::{
    Theme, display_width, render_lines_to_ansi, shimmer_spans, spinner_frame, truncate_to_width,
};
use crate::watch::HistorySink;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    cursor,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{self, ClearType, disable_raw_mode, enable_raw_mode},
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Terminal, TerminalOptions, Viewport};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const MAX_EDITOR_ROWS: u16 = 8;
const MAX_POPUP_ROWS: usize = 8;

#[derive(Clone)]
pub struct Output(Option<mpsc::Sender<Vec<Line<'static>>>>);

impl Output {
    pub fn lines(&self, lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        if let Some(sender) = &self.0 {
            let _ = sender.send(lines);
        } else {
            for row in render_lines_to_ansi(&lines, 100, false) {
                println!("{row}");
            }
        }
    }

    pub fn line(&self, text: impl std::fmt::Display) {
        let s = text.to_string();
        let lines = s.split('\n').map(|row| Line::raw(row.to_owned())).collect();
        self.lines(lines);
    }

    pub fn sink(&self) -> Option<HistorySink> {
        let sender = self.0.clone()?;
        Some(Arc::new(move |lines| {
            sender.send(lines).map_err(io::Error::other)
        }))
    }
}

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

    pub fn text(&self) -> String {
        self.0.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn visual_lines(&self, editor_width: u16) -> u16 {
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

    fn command_query(&self) -> Option<&str> {
        let [line] = self.0.lines() else {
            return None;
        };
        (self.0.cursor().1 == line.chars().count()).then_some(line)
    }

    fn at_mention_query(&self) -> Option<(usize, usize, String)> {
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

    fn dollar_skill_query(&self) -> Option<(usize, usize, String)> {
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
        *self = Self::new(&format!("{leading}{}{space}", entry.name));
    }

    fn insert_at_mention(&mut self, start_col: usize, end_col: usize, path: &str) {
        let DataCursor(row, _) = self.0.cursor();
        self.0
            .move_cursor(CursorMove::Jump(row as u16, start_col as u16));
        self.0.delete_str(end_col.saturating_sub(start_col));
        self.0.insert_str(format!("@{path} "));
    }

    fn insert_skill(&mut self, start_col: usize, end_col: usize, name: &str) {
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

    fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    fn up(&mut self, composer: &mut Composer) -> bool {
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
        *composer = Composer::new(&self.entries[next]);
        true
    }

    fn down(&mut self, composer: &mut Composer) -> bool {
        let Some(idx) = self.cursor else {
            return false;
        };
        if idx + 1 < self.entries.len() {
            let next = idx + 1;
            self.cursor = Some(next);
            *composer = Composer::new(&self.entries[next]);
        } else {
            self.cursor = None;
            let draft = self.saved_draft.take().unwrap_or_default();
            *composer = Composer::new(&draft);
        }
        true
    }
}

#[derive(Clone, Default)]
pub struct HudState {
    pub project_name: String,
    pub project_root: String,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub context_usage: Option<ContextUsage>,
    pub thread_title: Option<String>,
    pub status: String,
    pub running: bool,
    pub elapsed: Option<Duration>,
    pub activity: Option<String>,
    pub streaming_preview: Option<Line<'static>>,
    pub queued_prompts: Vec<String>,
    pub pending_request_id: Option<String>,
    pub pending_request_summary: Option<String>,
    pub project_open: bool,
}

pub enum Action {
    Submit(String),
    CommandPalette,
    OpenRequest,
    OpenThreadPicker,
    OpenActivity,
    Interrupt,
    ClearScreen,
    Back,
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Composer { project_open: bool },
    Command { project_open: bool },
}

impl Mode {
    fn project_open(self) -> bool {
        match self {
            Self::Composer { project_open } | Self::Command { project_open } => project_open,
        }
    }
}

enum Popup {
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

impl Popup {
    fn len(&self) -> usize {
        match self {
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
            Self::Commands { selected, .. }
            | Self::Files { selected, .. }
            | Self::Skills { selected, .. } => *selected,
        }
    }

    fn render(&self, area: Rect, buf: &mut ratatui::buffer::Buffer, theme: Theme) {
        use ratatui::widgets::Widget;
        let count = area.height as usize;
        if count == 0 || area.width == 0 || self.is_empty() {
            return;
        }
        let sel = self.selected_idx();
        let start = sel.saturating_sub(count.saturating_sub(1));
        let w = area.width as usize;

        let lines: Vec<Line<'static>> = match self {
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

        Paragraph::new(lines).render(area, buf);
    }
}

pub struct Ui(Option<Inline>);

struct Inline {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    incoming: mpsc::Receiver<Vec<Line<'static>>>,
    theme: Theme,
    viewport_top: u16,
    area: Rect,
    term_size: (u16, u16),
    _mode: RawMode,
}

struct RawMode;

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableBracketedPaste, cursor::Show);
    }
}

impl Ui {
    pub fn open(theme: Theme) -> io::Result<(Self, Output)> {
        if !io::stdin().is_terminal()
            || !io::stdout().is_terminal()
            || std::env::var("TERM").is_ok_and(|term| term == "dumb")
        {
            return Ok((Self(None), Output(None)));
        }
        let (sender, incoming) = mpsc::channel();
        enable_raw_mode()?;
        let mode = RawMode;
        execute!(io::stdout(), EnableBracketedPaste)?;
        let term_size = terminal::size()?;
        let (_, cur_row) = cursor::position().unwrap_or((0, 0));
        let viewport_top = cur_row.min(term_size.1.saturating_sub(1));
        let area = Rect::new(0, viewport_top, term_size.0, 1);
        let terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )?;
        Ok((
            Self(Some(Inline {
                terminal,
                incoming,
                theme,
                viewport_top,
                area,
                term_size,
                _mode: mode,
            })),
            Output(Some(sender)),
        ))
    }

    pub fn is_interactive(&self) -> bool {
        self.0.is_some()
    }

    pub fn terminal_width(&self) -> usize {
        self.0
            .as_ref()
            .map_or(80, |inline| inline.term_size.0.max(20) as usize)
    }

    pub fn clear_screen(&mut self) -> io::Result<()> {
        if let Some(inline) = &mut self.0 {
            inline.clear_screen()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(inline) = &mut self.0 {
            let _ = inline.flush_output(1)?;
        }
        Ok(())
    }

    pub fn suspend_for_alt_screen(&mut self) -> io::Result<()> {
        if let Some(inline) = &mut self.0 {
            inline.prepare_for_alt_screen()?;
        }
        Ok(())
    }

    pub fn resume_after_alt_screen(&mut self) -> io::Result<()> {
        if let Some(inline) = &mut self.0 {
            inline.rebind_after_alt_screen()?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read(
        &mut self,
        composer: &mut Composer,
        mode: Mode,
        placeholder: &str,
        hud: impl Fn() -> HudState,
        files: &mut FileIndex,
        skills: &mut SkillIndex,
        history: &mut PromptHistory,
        deferred_request_id: Option<&str>,
    ) -> io::Result<Action> {
        let Some(inline) = &mut self.0 else {
            let state = hud();
            if matches!(mode, Mode::Composer { .. }) {
                println!(
                    "{} · {} · {}",
                    state.project_name,
                    state.thread_title.as_deref().unwrap_or("new thread"),
                    state.status
                );
            }
            let prompt_label = match mode {
                Mode::Composer { .. } => "›",
                Mode::Command { .. } => "Command ›",
            };
            print!("{prompt_label} ");
            io::stdout().flush()?;
            let mut line = String::new();
            return if io::stdin().read_line(&mut line)? == 0 {
                Ok(Action::Exit)
            } else {
                Ok(Action::Submit(
                    line.trim_end_matches(['\r', '\n']).to_owned(),
                ))
            };
        };

        composer.set_placeholder(placeholder);
        let mut dirty = true;
        let mut selection = 0usize;
        let mut dismissed = false;
        let mut ctrl_c_armed: Option<Instant> = None;
        let mut transient_notice: Option<(String, Instant)> = None;
        let mut last_tick = Instant::now();
        let mut last_usage = None;
        let mut last_model = None;

        loop {
            let hud_state = hud();

            if matches!(mode, Mode::Composer { .. })
                && composer.is_empty()
                && let Some(req_id) = &hud_state.pending_request_id
                && deferred_request_id != Some(req_id.as_str())
            {
                let _ = inline.flush_output(1)?;
                return Ok(Action::OpenRequest);
            }

            if let Some((_, until)) = &transient_notice
                && Instant::now() >= *until
            {
                transient_notice = None;
                dirty = true;
            }
            if let Some(armed_at) = ctrl_c_armed
                && armed_at.elapsed() >= Duration::from_secs(2)
            {
                ctrl_c_armed = None;
            }

            let popup = build_popup(composer, mode, files, skills, selection, dismissed);
            if !popup.is_empty() && selection >= popup.len() {
                selection = 0;
            }

            let desired_h =
                composer_desired_height(composer, &hud_state, popup.row_count(), inline.term_size);
            let output_changed = inline.flush_output(desired_h)?;

            let tick_due = hud_state.running && last_tick.elapsed() >= Duration::from_millis(75);
            if dirty
                || output_changed
                || tick_due
                || last_usage != hud_state.context_usage
                || last_model != hud_state.model
            {
                inline.draw_composer(
                    composer,
                    mode,
                    &hud_state,
                    &popup,
                    transient_notice.as_ref().map(|(s, _)| s.as_str()),
                )?;
                dirty = false;
                last_usage = hud_state.context_usage;
                last_model = hud_state.model.clone();
                if tick_due {
                    last_tick = Instant::now();
                }
            }

            let poll_ms = if hud_state.running { 60 } else { 100 };
            if !event::poll(Duration::from_millis(poll_ms))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    let alt_or_shift = key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
                    if !(ctrl && key.code == KeyCode::Char('c')) {
                        ctrl_c_armed = None;
                    }

                    match key.code {
                        KeyCode::Enter if alt_or_shift => {
                            composer.0.insert_newline();
                            history.reset();
                        }
                        KeyCode::Char('j') if ctrl => {
                            composer.0.insert_newline();
                            history.reset();
                        }
                        KeyCode::Tab => match &popup {
                            Popup::Commands { entries, selected } if !entries.is_empty() => {
                                composer.complete_command(entries[*selected]);
                                selection = 0;
                                dismissed = true;
                            }
                            Popup::Files {
                                start_col,
                                end_col,
                                paths,
                                selected,
                            } if !paths.is_empty() => {
                                let rel = relative_path(&paths[*selected], &hud_state.project_root);
                                composer.insert_at_mention(*start_col, *end_col, &rel);
                                selection = 0;
                                dismissed = true;
                            }
                            Popup::Skills {
                                start_col,
                                end_col,
                                skills,
                                selected,
                            } if !skills.is_empty() => {
                                composer.insert_skill(
                                    *start_col,
                                    *end_col,
                                    &skills[*selected].name,
                                );
                                selection = 0;
                                dismissed = true;
                            }
                            _ => {}
                        },
                        KeyCode::Enter => match &popup {
                            Popup::Commands { entries, selected } if !entries.is_empty() => {
                                let entry = entries[*selected];
                                if entry.runs_immediately() {
                                    history.reset();
                                    return Ok(Action::Submit(entry.name.to_owned()));
                                }
                                composer.complete_command(entry);
                                selection = 0;
                                dismissed = true;
                            }
                            Popup::Files {
                                start_col,
                                end_col,
                                paths,
                                selected,
                            } if !paths.is_empty() => {
                                let rel = relative_path(&paths[*selected], &hud_state.project_root);
                                composer.insert_at_mention(*start_col, *end_col, &rel);
                                selection = 0;
                                dismissed = true;
                            }
                            Popup::Skills {
                                start_col,
                                end_col,
                                skills,
                                selected,
                            } if !skills.is_empty() => {
                                composer.insert_skill(
                                    *start_col,
                                    *end_col,
                                    &skills[*selected].name,
                                );
                                selection = 0;
                                dismissed = true;
                            }
                            _ => {
                                let text = composer.text();
                                return Ok(Action::Submit(text));
                            }
                        },
                        KeyCode::Up if !popup.is_empty() => {
                            let len = popup.len();
                            selection = if selection == 0 {
                                len - 1
                            } else {
                                selection - 1
                            };
                        }
                        KeyCode::Down if !popup.is_empty() => {
                            selection = (selection + 1) % popup.len();
                        }
                        KeyCode::Up
                            if !alt_or_shift
                                && !ctrl
                                && (composer.0.lines().len() == 1 || history.is_browsing())
                                && history.up(composer) =>
                        {
                            selection = 0;
                            dismissed = true;
                        }
                        KeyCode::Down
                            if !alt_or_shift
                                && !ctrl
                                && history.is_browsing()
                                && history.down(composer) =>
                        {
                            selection = 0;
                            dismissed = true;
                        }
                        KeyCode::Esc if !popup.is_empty() => {
                            selection = 0;
                            dismissed = true;
                        }
                        KeyCode::Esc if matches!(mode, Mode::Command { .. }) => {
                            return Ok(Action::Back);
                        }
                        KeyCode::Esc if hud_state.running => {
                            return Ok(Action::Interrupt);
                        }
                        KeyCode::Esc => {}
                        KeyCode::Char('p') if ctrl && matches!(mode, Mode::Composer { .. }) => {
                            return Ok(Action::CommandPalette);
                        }
                        KeyCode::Char('t') if ctrl && hud_state.project_open => {
                            return Ok(Action::OpenThreadPicker);
                        }
                        KeyCode::Char('o') if ctrl && hud_state.project_open => {
                            return Ok(Action::OpenActivity);
                        }
                        KeyCode::Char('l') if ctrl => {
                            return Ok(Action::ClearScreen);
                        }
                        KeyCode::Char('d') if ctrl && composer.is_empty() => {
                            return Ok(Action::Exit);
                        }
                        KeyCode::Char('c') if ctrl => {
                            if !popup.is_empty() {
                                selection = 0;
                                dismissed = true;
                            } else if matches!(mode, Mode::Command { .. }) {
                                return Ok(Action::Back);
                            } else if !composer.is_empty() {
                                *composer = Composer::default();
                                composer.set_placeholder(placeholder);
                                history.reset();
                                transient_notice = Some((
                                    "Cleared input".into(),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            } else if ctrl_c_armed.is_some() {
                                return Ok(Action::Exit);
                            } else {
                                ctrl_c_armed = Some(Instant::now());
                                transient_notice = Some((
                                    "Press Ctrl+C again to quit".into(),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                        }
                        _ => {
                            composer.0.input(key);
                            history.reset();
                            selection = 0;
                            dismissed = false;
                        }
                    }
                    dirty = true;
                }
                Event::Paste(text) => {
                    composer.0.insert_str(crate::terminal_text(
                        &text.replace("\r\n", "\n").replace('\r', "\n"),
                    ));
                    history.reset();
                    selection = 0;
                    dismissed = false;
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
    }

    pub fn run_overlay(
        &mut self,
        overlay: &mut Overlay,
        hud: impl Fn() -> HudState,
    ) -> io::Result<OverlayResult> {
        let Some(inline) = &mut self.0 else {
            return Ok(OverlayResult::Cancelled);
        };
        let mut dirty = true;
        let mut last_tick = Instant::now();
        loop {
            let hud_state = hud();
            let max_h = inline.term_size.1.saturating_sub(2).clamp(6, 16);
            let overlay_h = overlay.desired_height(inline.term_size.0, max_h);
            let status_h = u16::from(hud_state.running);
            let desired_h = (overlay_h + status_h).min(inline.term_size.1.saturating_sub(1).max(1));
            let output_changed = inline.flush_output(desired_h)?;
            let tick_due = hud_state.running && last_tick.elapsed() >= Duration::from_millis(75);
            if dirty || output_changed || tick_due {
                inline.draw_overlay(overlay, &hud_state)?;
                dirty = false;
                if tick_due {
                    last_tick = Instant::now();
                }
            }
            let poll_ms = if hud_state.running { 60 } else { 100 };
            if !event::poll(Duration::from_millis(poll_ms))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    match overlay.handle_key(key) {
                        OverlayOutcome::Continue => dirty = true,
                        OverlayOutcome::Submit(result) => return Ok(result),
                        OverlayOutcome::Cancel => return Ok(OverlayResult::Cancelled),
                    }
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        if let Some(inline) = &mut self.0 {
            let _ = inline.flush_pending_only();
            let _ = execute!(
                inline.terminal.backend_mut(),
                cursor::MoveTo(0, inline.area.top()),
                terminal::Clear(ClearType::FromCursorDown),
                cursor::MoveTo(0, inline.area.top())
            );
        }
    }
}

fn build_popup(
    composer: &Composer,
    mode: Mode,
    files: &mut FileIndex,
    skills: &mut SkillIndex,
    selection: usize,
    dismissed: bool,
) -> Popup {
    if dismissed {
        return Popup::Commands {
            entries: Vec::new(),
            selected: 0,
        };
    }
    if let Some(query) = composer.command_query() {
        let entries = commands::matching(query, mode.project_open());
        if !entries.is_empty() {
            let clamped = selection.min(entries.len().saturating_sub(1));
            return Popup::Commands {
                entries,
                selected: clamped,
            };
        }
    }
    if matches!(mode, Mode::Composer { project_open: true })
        && let Some((start_col, end_col, query)) = composer.dollar_skill_query()
    {
        let matched = skills.matches(&query);
        if !matched.is_empty() {
            let clamped = selection.min(matched.len().saturating_sub(1));
            return Popup::Skills {
                start_col,
                end_col,
                skills: matched,
                selected: clamped,
            };
        }
    }
    if matches!(mode, Mode::Composer { project_open: true })
        && let Some((start_col, end_col, query)) = composer.at_mention_query()
    {
        let paths = files.matches(&query, 32);
        if !paths.is_empty() {
            let clamped = selection.min(paths.len().saturating_sub(1));
            return Popup::Files {
                start_col,
                end_col,
                paths,
                selected: clamped,
            };
        }
    }
    Popup::Commands {
        entries: Vec::new(),
        selected: 0,
    }
}

fn composer_desired_height(
    composer: &Composer,
    hud: &HudState,
    popup_rows: usize,
    term_size: (u16, u16),
) -> u16 {
    let w = term_size.0;
    let preview_h = u16::from(hud.streaming_preview.is_some());
    let status_h = u16::from(hud.running || hud.status == "queued");
    let banner_h = u16::from(hud.pending_request_summary.is_some());
    let queued_h = queued_display_rows(hud.queued_prompts.len());
    let editor_h = composer.visual_lines(w.saturating_sub(2));
    // top_rule (1) + editor_h + bottom_rule (1) + popup + footer (1)
    let total =
        preview_h + status_h + banner_h + queued_h + 1 + editor_h + 1 + popup_rows as u16 + 1;
    let max_h = term_size.1.saturating_sub(1).max(1);
    total.clamp(4.min(max_h), max_h)
}

fn queued_display_rows(count: usize) -> u16 {
    match count {
        0 => 0,
        1 => 1,
        _ => 2,
    }
}

fn scroll_lines(output: &mut impl Write, count: u16) -> io::Result<()> {
    for _ in 0..count {
        output.write_all(b"\r\n")?;
    }
    Ok(())
}

impl Inline {
    fn clear_screen(&mut self) -> io::Result<()> {
        let size = terminal::size()?;
        self.term_size = size;
        let out = self.terminal.backend_mut();
        out.write_all(b"\x1b[?2026h")?;
        execute!(out, terminal::Clear(ClearType::All), cursor::MoveTo(0, 0))?;
        out.write_all(b"\x1b[?2026l")?;
        out.flush()?;
        self.viewport_top = 0;
        self.area = Rect::new(0, 0, size.0, 1);
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(self.area),
            },
        )?;
        Ok(())
    }

    fn prepare_for_alt_screen(&mut self) -> io::Result<()> {
        self.flush_pending_only()?;
        execute!(
            self.terminal.backend_mut(),
            cursor::MoveTo(0, self.area.top()),
            terminal::Clear(ClearType::FromCursorDown)
        )?;
        Ok(())
    }

    fn rebind_after_alt_screen(&mut self) -> io::Result<()> {
        let size = terminal::size()?;
        self.term_size = size;
        self.viewport_top = self.viewport_top.min(size.1.saturating_sub(1));
        self.area = Rect::new(0, self.viewport_top, size.0, 1);
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(self.area),
            },
        )?;
        Ok(())
    }

    fn flush_pending_only(&mut self) -> io::Result<()> {
        let batches: Vec<_> = self.incoming.try_iter().collect();
        if batches.is_empty() {
            return Ok(());
        }
        let all_lines: Vec<Line<'static>> = batches.into_iter().flatten().collect();
        let w = self.term_size.0.max(20) as usize;
        let h = self.term_size.1.max(1);
        let rendered = render_lines_to_ansi(&all_lines, w, self.theme.color);
        if rendered.is_empty() {
            return Ok(());
        }
        let out = self.terminal.backend_mut();
        execute!(
            out,
            cursor::MoveTo(0, self.viewport_top),
            terminal::Clear(ClearType::FromCursorDown)
        )?;
        for row in &rendered {
            write!(out, "{row}\r\n")?;
        }
        out.flush()?;
        self.viewport_top =
            (self.viewport_top as usize + rendered.len()).min(h.saturating_sub(1) as usize) as u16;
        self.area = Rect::new(0, self.viewport_top, self.term_size.0, 1);
        Ok(())
    }

    fn flush_output(&mut self, desired_h: u16) -> io::Result<bool> {
        let size = terminal::size()?;
        if size.0 == 0 || size.1 == 0 {
            return Ok(false);
        }
        let resized = size != self.term_size;
        let batches: Vec<_> = self.incoming.try_iter().collect();
        let all_lines: Vec<Line<'static>> = batches.into_iter().flatten().collect();
        let rendered = if all_lines.is_empty() {
            Vec::new()
        } else {
            render_lines_to_ansi(&all_lines, size.0 as usize, self.theme.color)
        };

        let mut did_clear = false;
        let out = self.terminal.backend_mut();

        if resized {
            out.write_all(b"\x1b[?2026h")?;
            self.term_size = size;
            let clear_top = self.area.top().min(self.viewport_top).min(size.1 - 1);
            execute!(
                out,
                cursor::MoveTo(0, clear_top),
                terminal::Clear(ClearType::FromCursorDown)
            )?;
            self.viewport_top = clear_top;
            did_clear = true;
        }

        if !rendered.is_empty() {
            if !did_clear {
                out.write_all(b"\x1b[?2026h")?;
            }
            execute!(
                out,
                cursor::MoveTo(0, self.viewport_top),
                terminal::Clear(ClearType::FromCursorDown)
            )?;
            for row in &rendered {
                write!(out, "{row}\r\n")?;
            }
            self.viewport_top = (self.viewport_top as usize + rendered.len())
                .min(size.1.saturating_sub(1) as usize) as u16;
            did_clear = true;
        }

        let rows = desired_h.clamp(1, size.1.saturating_sub(1).max(1));
        if self.viewport_top + rows > size.1 {
            let overflow = self.viewport_top + rows - size.1;
            let out = self.terminal.backend_mut();
            if !did_clear {
                out.write_all(b"\x1b[?2026h")?;
            }
            if rendered.is_empty() {
                let clear_top = self.area.top().min(self.viewport_top).min(size.1 - 1);
                execute!(
                    out,
                    cursor::MoveTo(0, clear_top),
                    terminal::Clear(ClearType::FromCursorDown),
                    cursor::MoveTo(0, size.1 - 1)
                )?;
            } else {
                execute!(out, cursor::MoveTo(0, size.1 - 1))?;
            }
            scroll_lines(out, overflow)?;
            self.viewport_top = size.1 - rows;
            did_clear = true;
        }

        let new_area = Rect::new(0, self.viewport_top, size.0, rows);
        if new_area != self.area && !did_clear {
            let out = self.terminal.backend_mut();
            out.write_all(b"\x1b[?2026h")?;
            let clear_top = self.area.top().min(new_area.top()).min(size.1 - 1);
            execute!(
                out,
                cursor::MoveTo(0, clear_top),
                terminal::Clear(ClearType::FromCursorDown)
            )?;
            did_clear = true;
        }

        let changed = new_area != self.area || did_clear;
        if did_clear {
            let out = self.terminal.backend_mut();
            out.write_all(b"\x1b[?2026l")?;
            out.flush()?;
        }

        if changed {
            self.area = new_area;
            self.terminal = Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fixed(new_area),
                },
            )?;
        }
        Ok(changed)
    }

    fn draw_composer(
        &mut self,
        composer: &mut Composer,
        mode: Mode,
        hud: &HudState,
        popup: &Popup,
        transient_notice: Option<&str>,
    ) -> io::Result<()> {
        let theme = self.theme;
        composer.0.remove_block();
        let w = self.area.width;

        self.terminal.draw(|frame| {
            let area = frame.area();
            if area.height == 0 || area.width == 0 {
                return;
            }
            if area.height < 4 {
                frame.render_widget(&composer.0, area);
                return;
            }

            let show_preview = hud.streaming_preview.is_some();
            let show_status = hud.running || hud.status == "queued";
            let show_banner = hud.pending_request_summary.is_some();
            let queued_h = queued_display_rows(hud.queued_prompts.len());
            let popup_h = popup.row_count() as u16;
            let fixed_other = u16::from(show_preview)
                + u16::from(show_status)
                + u16::from(show_banner)
                + queued_h
                + 1 // top rule
                + 1 // bottom rule
                + popup_h
                + 1; // footer
            let editor_h = area.height.saturating_sub(fixed_other).max(1);

            let [
                preview_area,
                status_area,
                banner_area,
                queued_area,
                top_rule_area,
                editor_area,
                bottom_rule_area,
                popup_area,
                footer_area,
            ] = Layout::vertical([
                Constraint::Length(u16::from(show_preview)),
                Constraint::Length(u16::from(show_status)),
                Constraint::Length(u16::from(show_banner)),
                Constraint::Length(queued_h),
                Constraint::Length(1),
                Constraint::Length(editor_h),
                Constraint::Length(1),
                Constraint::Length(popup_h),
                Constraint::Length(1),
            ])
            .areas(area);

            if let Some(preview) = &hud.streaming_preview {
                frame.render_widget(Paragraph::new(preview.clone()), preview_area);
            }

            if show_status {
                render_status_bar(status_area, frame.buffer_mut(), hud, theme);
            }

            if show_banner && let Some(summary) = &hud.pending_request_summary {
                let text = format!(
                    "▲ {} — Press Enter or /requests to respond (draft kept)",
                    one_line(summary)
                );
                frame.render_widget(
                    Paragraph::new(truncate_to_width(&text, banner_area.width as usize))
                        .style(theme.warning_bold()),
                    banner_area,
                );
            }

            if queued_h > 0 {
                render_queued_strip(queued_area, frame.buffer_mut(), &hud.queued_prompts, theme);
            }

            let rule = "─".repeat(w as usize);
            frame.render_widget(
                Paragraph::new(rule.as_str()).style(theme.border()),
                top_rule_area,
            );

            let [gutter_area, input_area] =
                Layout::horizontal([Constraint::Length(2), Constraint::Min(1)]).areas(editor_area);
            let prompt_glyph = match mode {
                Mode::Command { .. } | Mode::Composer { project_open: true } => {
                    Span::styled("› ", theme.accent_bold())
                }
                Mode::Composer {
                    project_open: false,
                } => Span::styled("› ", theme.warning_bold()),
            };
            frame.render_widget(Paragraph::new(prompt_glyph), gutter_area);
            frame.render_widget(&composer.0, input_area);

            frame.render_widget(
                Paragraph::new(rule.as_str()).style(theme.border()),
                bottom_rule_area,
            );

            if popup_h > 0 {
                popup.render(popup_area, frame.buffer_mut(), theme);
            }

            render_footer(
                footer_area,
                frame.buffer_mut(),
                mode,
                hud,
                !popup.is_empty(),
                transient_notice,
                theme,
            );
        })?;
        Ok(())
    }

    fn draw_overlay(&mut self, overlay: &Overlay, hud: &HudState) -> io::Result<()> {
        let theme = self.theme;
        self.terminal.draw(|frame| {
            let area = frame.area();
            if area.height == 0 || area.width == 0 {
                return;
            }
            if hud.running && area.height >= 6 {
                let [status_area, card_area] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
                render_status_bar(status_area, frame.buffer_mut(), hud, theme);
                overlay.render(card_area, frame, theme);
            } else {
                overlay.render(area, frame, theme);
            }
        })?;
        Ok(())
    }
}

fn render_status_bar(area: Rect, buf: &mut ratatui::buffer::Buffer, hud: &HudState, theme: Theme) {
    use ratatui::widgets::Widget;
    if area.height == 0 || area.width == 0 {
        return;
    }
    let elapsed_ms = hud.elapsed.map_or(0, |d| d.as_millis());
    let secs = hud.elapsed.map_or(0, |d| d.as_secs());
    let label = if hud.status == "queued" {
        "Queued".to_owned()
    } else if let Some(activity) = &hud.activity {
        format!("Working · {activity}")
    } else {
        "Working".to_owned()
    };
    let tail = if hud.status == "queued" {
        "  (waiting for active turn)".to_owned()
    } else {
        format!("  ({secs}s • esc to interrupt)")
    };
    let max_label_w = (area.width as usize).saturating_sub(display_width(&tail) + 3);
    let label = truncate_to_width(&label, max_label_w);

    let mut spans = vec![Span::styled(
        format!("{} ", spinner_frame(elapsed_ms)),
        theme.accent_bold(),
    )];
    spans.extend(shimmer_spans(&label, elapsed_ms, theme));
    spans.push(Span::styled(tail, theme.dim()));

    Paragraph::new(Line::from(spans)).render(area, buf);
}

fn render_queued_strip(
    area: Rect,
    buf: &mut ratatui::buffer::Buffer,
    queued: &[String],
    theme: Theme,
) {
    use ratatui::widgets::Widget;
    let w = area.width as usize;
    let mut lines = Vec::new();
    if let Some(first) = queued.first() {
        let preview = truncate_to_width(&one_line(first), w.saturating_sub(14));
        lines.push(Line::from(vec![
            Span::styled("  ↳ ", theme.accent()),
            Span::styled("Queued: ", theme.dim()),
            Span::styled(preview, theme.dim()),
        ]));
    }
    if queued.len() > 1 && area.height >= 2 {
        let rest = if queued.len() == 2 {
            truncate_to_width(&one_line(&queued[1]), w.saturating_sub(14))
        } else {
            format!("+{} more queued", queued.len() - 1)
        };
        lines.push(Line::from(vec![
            Span::styled("  ↳ ", theme.accent()),
            Span::styled(rest, theme.dim()),
        ]));
    }
    Paragraph::new(lines).render(area, buf);
}

fn render_footer(
    area: Rect,
    buf: &mut ratatui::buffer::Buffer,
    mode: Mode,
    hud: &HudState,
    popup_open: bool,
    transient_notice: Option<&str>,
    theme: Theme,
) {
    use ratatui::widgets::Widget;
    if area.height == 0 || area.width == 0 {
        return;
    }
    let w = area.width as usize;

    let left_text = if let Some(notice) = transient_notice {
        notice
    } else if popup_open {
        "↑↓ select · Tab complete · Enter choose · Esc dismiss"
    } else {
        match mode {
            Mode::Command { .. } => "Enter run · Tab complete · Esc back",
            Mode::Composer {
                project_open: false,
            } => "/project open · /add-project register cwd · Ctrl+D exit",
            Mode::Composer { project_open: true } if hud.running => {
                "Enter queue · / commands · $ skills · @ files · Esc interrupt"
            }
            Mode::Composer { project_open: true } => {
                "/ commands · $ skills · @ files · Ctrl+T threads · Ctrl+O activity"
            }
        }
    };

    let model = hud
        .model
        .as_deref()
        .map(one_line)
        .or_else(|| hud.project_open.then(|| "T3 default".to_owned()));
    let model_info = model.map(|name| {
        let usage = hud
            .context_usage
            .map(ContextUsage::label)
            .unwrap_or_else(|| "Context —".to_owned());
        format!("{name} · {usage}")
    });
    let project = match &hud.branch {
        Some(branch) if !branch.is_empty() => {
            format!("{} ({})", one_line(&hud.project_name), one_line(branch))
        }
        _ => one_line(&hud.project_name),
    };
    let right_text = match &model_info {
        Some(info)
            if !project.is_empty() && display_width(info) + display_width(&project) + 21 <= w =>
        {
            format!("{info} · {project}")
        }
        Some(info) => info.clone(),
        None => project,
    };
    let right_w = display_width(&right_text);
    let left_style = if transient_notice.is_some() {
        theme.accent()
    } else {
        theme.dim()
    };

    if right_w > 0 && right_w + 18 <= w {
        let max_left = w - right_w - 2;
        let left_fit = truncate_to_width(left_text, max_left);
        let pad = w.saturating_sub(display_width(&left_fit) + right_w);
        let line = Line::from(vec![
            Span::styled(left_fit, left_style),
            Span::raw(" ".repeat(pad)),
            Span::styled(right_text, theme.dim()),
        ]);
        Paragraph::new(line).render(area, buf);
    } else {
        Paragraph::new(truncate_to_width(
            model_info.as_deref().unwrap_or(left_text),
            w,
        ))
        .style(left_style)
        .render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_mention_detects_and_replaces_workspace_token() {
        let mut composer = Composer::new("inspect @src/u");
        let (start, end, query) = composer.at_mention_query().unwrap();
        assert_eq!((start, end, query.as_str()), (8, 14, "src/u"));
        composer.insert_at_mention(start, end, "src/ui.rs");
        assert_eq!(composer.text(), "inspect @src/ui.rs ");
        assert!(composer.at_mention_query().is_none());
    }

    #[test]
    fn dollar_skill_detects_filters_currency_and_replaces_mid_line() {
        let mut composer = Composer::new("please use $pl");
        let (start, end, query) = composer.dollar_skill_query().unwrap();
        assert_eq!((start, end, query.as_str()), (11, 14, "pl"));
        composer.insert_skill(start, end, "plan");
        assert_eq!(composer.text(), "please use $plan ");
        assert!(composer.dollar_skill_query().is_none());

        assert!(Composer::new("costs $50").dollar_skill_query().is_none());
        assert!(Composer::new("foo$bar").dollar_skill_query().is_none());
        assert!(Composer::new("$12.50").dollar_skill_query().is_none());

        let mut appended = Composer::new("inspect");
        appended.append_skill("code-review");
        assert_eq!(appended.text(), "inspect $code-review ");
    }

    #[test]
    fn prompt_history_preserves_unsent_draft_when_browsing() {
        let mut history = PromptHistory::default();
        history.push("first prompt");
        history.push("second prompt");
        let mut composer = Composer::new("wip draft");
        assert!(history.up(&mut composer));
        assert_eq!(composer.text(), "second prompt");
        assert!(history.up(&mut composer));
        assert_eq!(composer.text(), "first prompt");
        assert!(history.down(&mut composer));
        assert_eq!(composer.text(), "second prompt");
        assert!(history.down(&mut composer));
        assert_eq!(composer.text(), "wip draft");
    }
}
