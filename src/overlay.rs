use crate::history::{relative_path, shorten_path};
use crate::live::{ActivityItem, ActivityKind};
use crate::models::ModelChoice;
use crate::requests::{Decision, Question, Request, Response, default_decisions};
use crate::skills::Skill;
use crate::t3::{Project, Thread};
use crate::theme::{Theme, display_width, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use ratatui_textarea::{CursorMove, TextArea};
use serde_json::{Map, Value, json};
use std::io;
use std::time::Duration;

#[derive(Debug, PartialEq)]
pub enum OverlayOutcome<T> {
    Continue,
    Submit(T),
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectChoice {
    Open(String),
    RegisterCwd,
}

pub enum OverlayResult {
    Approval(Response),
    Question(Response),
    RetryResponse,
    Thread(String),
    Project(ProjectChoice),
    Skill(String),
    Model(String),
    Cancelled,
}

pub enum Overlay {
    Approval(ApprovalOverlay),
    Question(Box<QuestionOverlay>),
    Retry(ApprovalOverlay),
    ThreadPicker(ThreadPickerOverlay),
    ProjectPicker(ProjectPickerOverlay),
    SkillPicker(CatalogPickerOverlay),
    ModelPicker(CatalogPickerOverlay),
}

impl Overlay {
    pub fn from_request(request: &Request) -> Self {
        match request {
            Request::ApprovalRequest {
                kind,
                prompt,
                reason,
                options,
                ..
            } => Self::Approval(ApprovalOverlay::new(
                kind.clone(),
                prompt.clone(),
                reason.clone(),
                options.clone(),
            )),
            Request::UserInputRequest { questions, .. } => {
                Self::Question(Box::new(QuestionOverlay::new(questions.clone())))
            }
        }
    }

    pub fn retry_request(request: &Request) -> Self {
        Self::Retry(ApprovalOverlay {
            title: " Retry response ".into(),
            prompt: Some(request.summary()),
            reason: None,
            options: vec![
                Decision {
                    decision: "defer".into(),
                    label: "Return to draft".into(),
                    warning: None,
                },
                Decision {
                    decision: "retry".into(),
                    label: "Retry saved response".into(),
                    warning: None,
                },
            ],
            selected: 0,
        })
    }

    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        match self {
            Self::Approval(o) | Self::Retry(o) => o.desired_height(width, max_height),
            Self::Question(o) => o.desired_height(width, max_height),
            Self::ThreadPicker(o) => o.desired_height(max_height),
            Self::ProjectPicker(o) => o.desired_height(max_height),
            Self::SkillPicker(o) | Self::ModelPicker(o) => o.desired_height(max_height),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<OverlayResult> {
        match self {
            Self::Approval(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(r) => OverlayOutcome::Submit(OverlayResult::Approval(r)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
            Self::Retry(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(Response::Decision(choice)) if choice == "retry" => {
                    OverlayOutcome::Submit(OverlayResult::RetryResponse)
                }
                _ => OverlayOutcome::Cancel,
            },
            Self::Question(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(r) => OverlayOutcome::Submit(OverlayResult::Question(r)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
            Self::ThreadPicker(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(id) => OverlayOutcome::Submit(OverlayResult::Thread(id)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
            Self::ProjectPicker(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(c) => OverlayOutcome::Submit(OverlayResult::Project(c)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
            Self::SkillPicker(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(name) => OverlayOutcome::Submit(OverlayResult::Skill(name)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
            Self::ModelPicker(o) => match o.handle_key(key) {
                OverlayOutcome::Continue => OverlayOutcome::Continue,
                OverlayOutcome::Submit(name) => OverlayOutcome::Submit(OverlayResult::Model(name)),
                OverlayOutcome::Cancel => OverlayOutcome::Cancel,
            },
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        match self {
            Self::Approval(o) | Self::Retry(o) => o.render(area, frame, theme),
            Self::Question(o) => o.render(area, frame, theme),
            Self::ThreadPicker(o) => o.render(area, frame, theme),
            Self::ProjectPicker(o) => o.render(area, frame, theme),
            Self::SkillPicker(o) | Self::ModelPicker(o) => o.render(area, frame, theme),
        }
    }
}

pub struct ApprovalOverlay {
    title: String,
    prompt: Option<String>,
    reason: Option<String>,
    options: Vec<Decision>,
    selected: usize,
}

impl ApprovalOverlay {
    pub fn new(
        kind: String,
        prompt: Option<String>,
        reason: Option<String>,
        options: Option<Vec<Decision>>,
    ) -> Self {
        let options = options
            .filter(|opts| !opts.is_empty())
            .unwrap_or_else(default_decisions);
        Self {
            title: format!(" Approval required · {} ", one_line(&kind)),
            prompt,
            reason,
            options,
            selected: 0,
        }
    }

    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        let inner_w = width.saturating_sub(4).max(16) as usize;
        let mut detail_rows = 0usize;
        for text in [&self.prompt, &self.reason].into_iter().flatten() {
            for line in terminal_text(text).split('\n') {
                detail_rows += textwrap::wrap(line, inner_w).len().max(1);
            }
        }
        if detail_rows > 0 {
            detail_rows += 1;
        }
        let warning_rows = usize::from(
            self.options
                .get(self.selected)
                .and_then(|opt| opt.warning.as_ref())
                .is_some(),
        );
        // border (2) + details + options + warning + hints (1)
        let total = 2 + detail_rows + self.options.len() + warning_rows + 1;
        (total as u16).clamp(5, max_height.max(5))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<Response> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => {
                if !self.options.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.options.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char('k') if !alt_or_ctrl => {
                if !self.options.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.options.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Down => {
                if !self.options.is_empty() {
                    self.selected = (self.selected + 1) % self.options.len();
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char('j') if !alt_or_ctrl => {
                if !self.options.is_empty() {
                    self.selected = (self.selected + 1) % self.options.len();
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl => {
                let idx = (d as usize) - ('1' as usize);
                if let Some(opt) = self.options.get(idx) {
                    OverlayOutcome::Submit(Response::Decision(opt.decision.clone()))
                } else {
                    OverlayOutcome::Continue
                }
            }
            KeyCode::Enter => {
                if let Some(opt) = self.options.get(self.selected) {
                    OverlayOutcome::Submit(Response::Decision(opt.decision.clone()))
                } else {
                    OverlayOutcome::Cancel
                }
            }
            KeyCode::Esc => OverlayOutcome::Cancel,
            KeyCode::Char('c') if ctrl => OverlayOutcome::Cancel,
            _ => OverlayOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.warning())
            .title(Span::styled(self.title.as_str(), theme.warning_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            return;
        }

        let [body_area, hint_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

        let mut lines: Vec<Line<'static>> = Vec::new();
        for text in [&self.prompt, &self.reason].into_iter().flatten() {
            for row in terminal_text(text).split('\n') {
                lines.push(Line::raw(row.to_owned()));
            }
        }
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        for (idx, opt) in self.options.iter().enumerate() {
            let active = idx == self.selected;
            let marker = if active { "›" } else { " " };
            let style = if active {
                theme.selected()
            } else {
                Style::default()
            };
            lines.push(Line::styled(
                format!("{marker} {}. {}", idx + 1, one_line(&opt.label)),
                style,
            ));
        }
        if let Some(warning) = self
            .options
            .get(self.selected)
            .and_then(|opt| opt.warning.as_ref())
        {
            lines.push(Line::from(vec![
                Span::styled("! ", theme.warning_bold()),
                Span::styled(one_line(warning), theme.warning()),
            ]));
        }

        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
        let hint = format!(
            "↑↓ select · 1-{} choose · Enter confirm · Esc defer (draft kept)",
            self.options.len().min(9)
        );
        frame.render_widget(
            Paragraph::new(truncate_to_width(&hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }
}

pub struct QuestionOverlay {
    questions: Vec<Question>,
    step: usize,
    answers: Map<String, Value>,
    selected: usize,
    checked: Vec<bool>,
    custom_mode: bool,
    custom_input: TextArea<'static>,
    error_hint: Option<String>,
}

impl QuestionOverlay {
    pub fn new(questions: Vec<Question>) -> Self {
        let mut overlay = Self {
            questions,
            step: 0,
            answers: Map::new(),
            selected: 0,
            checked: Vec::new(),
            custom_mode: false,
            custom_input: TextArea::default(),
            error_hint: None,
        };
        overlay.reset_for_step();
        overlay
    }

    fn current(&self) -> Option<&Question> {
        self.questions.get(self.step)
    }

    fn allows_custom(q: &Question) -> bool {
        q.allow_custom_answer != Some(false)
    }

    fn reset_for_step(&mut self) {
        self.selected = 0;
        self.error_hint = None;
        self.custom_input = TextArea::default();
        self.custom_input.set_cursor_line_style(Style::default());
        self.custom_input
            .set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let Some(q) = self.questions.get(self.step).cloned() else {
            self.checked.clear();
            self.custom_mode = false;
            return;
        };
        self.checked = vec![false; q.options.len()];
        if let Some(initial) = &q.initial_answer {
            if let Some(pos) = q
                .options
                .iter()
                .position(|c| c.value.as_deref() == Some(initial) || &c.label == initial)
            {
                self.selected = pos;
                if q.multi_select {
                    self.checked[pos] = true;
                }
            } else {
                self.custom_input.insert_str(terminal_text(initial));
                self.custom_input.move_cursor(CursorMove::End);
            }
        }
        self.custom_mode = q.options.is_empty();
    }

    fn row_count(q: &Question) -> usize {
        q.options.len() + usize::from(Self::allows_custom(q))
    }

    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        let Some(q) = self.current() else {
            return 5;
        };
        let inner_w = width.saturating_sub(4).max(16) as usize;
        let q_rows: usize = terminal_text(&q.question)
            .split('\n')
            .map(|line| textwrap::wrap(line, inner_w).len().max(1))
            .sum();
        let body_rows = if self.custom_mode {
            2
        } else {
            Self::row_count(q).min(8)
        };
        let extra = usize::from(self.error_hint.is_some());
        let total = 2 + q_rows + 1 + body_rows + extra + 1;
        (total as u16).clamp(6, max_height.max(6))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<Response> {
        let Some(q) = self.current().cloned() else {
            return OverlayOutcome::Cancel;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if self.custom_mode {
            match key.code {
                KeyCode::Esc => {
                    if !q.options.is_empty() {
                        self.custom_mode = false;
                        self.error_hint = None;
                        return OverlayOutcome::Continue;
                    }
                    return OverlayOutcome::Cancel;
                }
                KeyCode::Char('c') if ctrl => return OverlayOutcome::Cancel,
                KeyCode::Enter => {
                    let raw = self.custom_input.lines().join("\n");
                    if let Some(val) = q.answer(&raw) {
                        return self.commit_step(q.id, val);
                    }
                    self.error_hint = Some("Enter an answer before submitting.".into());
                    return OverlayOutcome::Continue;
                }
                _ => {
                    self.custom_input.input(key);
                    self.error_hint = None;
                    return OverlayOutcome::Continue;
                }
            }
        }

        let total_rows = Self::row_count(&q);
        let custom_idx = Self::allows_custom(&q).then_some(q.options.len());

        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);

        match key.code {
            KeyCode::Up => {
                if total_rows > 0 {
                    self.selected = if self.selected == 0 {
                        total_rows - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char('k') if !alt_or_ctrl => {
                if total_rows > 0 {
                    self.selected = if self.selected == 0 {
                        total_rows - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Down => {
                if total_rows > 0 {
                    self.selected = (self.selected + 1) % total_rows;
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char('j') if !alt_or_ctrl => {
                if total_rows > 0 {
                    self.selected = (self.selected + 1) % total_rows;
                }
                OverlayOutcome::Continue
            }
            KeyCode::Char(' ') if q.multi_select && self.selected < q.options.len() => {
                self.checked[self.selected] = !self.checked[self.selected];
                self.error_hint = None;
                OverlayOutcome::Continue
            }
            KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl && !q.multi_select => {
                let idx = (d as usize) - ('1' as usize);
                if Some(idx) == custom_idx {
                    self.selected = idx;
                    self.custom_mode = true;
                    self.error_hint = None;
                    return OverlayOutcome::Continue;
                }
                if let Some(choice) = q.options.get(idx) {
                    let val = json!(choice.value.as_deref().unwrap_or(&choice.label));
                    return self.commit_step(q.id, val);
                }
                OverlayOutcome::Continue
            }
            KeyCode::Enter => {
                if Some(self.selected) == custom_idx {
                    self.custom_mode = true;
                    self.error_hint = None;
                    return OverlayOutcome::Continue;
                }
                if q.multi_select {
                    let chosen: Vec<&str> = q
                        .options
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| {
                            self.checked
                                .get(i)
                                .copied()
                                .filter(|&v| v)
                                .map(|_| c.value.as_deref().unwrap_or(&c.label))
                        })
                        .collect();
                    if chosen.is_empty() && q.required == Some(true) {
                        self.error_hint = Some("Press Space to select at least one option.".into());
                        return OverlayOutcome::Continue;
                    }
                    return self.commit_step(q.id, json!(chosen));
                }
                if let Some(choice) = q.options.get(self.selected) {
                    let val = json!(choice.value.as_deref().unwrap_or(&choice.label));
                    return self.commit_step(q.id, val);
                }
                OverlayOutcome::Continue
            }
            KeyCode::Esc => OverlayOutcome::Cancel,
            KeyCode::Char('c') if ctrl => OverlayOutcome::Cancel,
            _ => OverlayOutcome::Continue,
        }
    }

    fn commit_step(&mut self, question_id: String, value: Value) -> OverlayOutcome<Response> {
        self.answers.insert(question_id, value);
        if self.step + 1 < self.questions.len() {
            self.step += 1;
            self.reset_for_step();
            OverlayOutcome::Continue
        } else {
            OverlayOutcome::Submit(Response::Answers(std::mem::take(&mut self.answers)))
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let Some(q) = self.current() else {
            return;
        };
        let step_tag = if self.questions.len() > 1 {
            format!(" ({}/{})", self.step + 1, self.questions.len())
        } else {
            String::new()
        };
        let header = one_line(&q.header);
        let title = if header.is_empty() {
            format!(" Question{step_tag} ")
        } else {
            format!(" {header}{step_tag} ")
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(title, theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            return;
        }

        let err_len = u16::from(self.error_hint.is_some());
        let [body_area, err_area, hint_area] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(err_len),
            Constraint::Length(1),
        ])
        .areas(inner);

        if self.custom_mode {
            let q_lines: Vec<Line<'static>> = terminal_text(&q.question)
                .split('\n')
                .map(|r| Line::raw(r.to_owned()))
                .collect();
            let q_h = (q_lines.len() as u16).min(body_area.height.saturating_sub(2).max(1));
            let [prompt_area, input_row] =
                Layout::vertical([Constraint::Length(q_h), Constraint::Min(1)]).areas(body_area);
            frame.render_widget(
                Paragraph::new(q_lines).wrap(Wrap { trim: false }),
                prompt_area,
            );
            let [gutter, field] =
                Layout::horizontal([Constraint::Length(2), Constraint::Min(1)]).areas(input_row);
            frame.render_widget(
                Paragraph::new(Span::styled("› ", theme.accent_bold())),
                gutter,
            );
            frame.render_widget(&self.custom_input, field);
        } else {
            let mut lines: Vec<Line<'static>> = terminal_text(&q.question)
                .split('\n')
                .map(|r| Line::raw(r.to_owned()))
                .collect();
            lines.push(Line::raw(""));
            let w = body_area.width as usize;
            for (idx, choice) in q.options.iter().enumerate() {
                let active = idx == self.selected;
                let marker = if active { "›" } else { " " };
                let style = if active {
                    theme.selected()
                } else {
                    Style::default()
                };
                let prefix = if q.multi_select {
                    let mark = if self.checked.get(idx).copied().unwrap_or(false) {
                        "x"
                    } else {
                        " "
                    };
                    format!("{marker} [{mark}] {}. ", idx + 1)
                } else {
                    format!("{marker} {}. ", idx + 1)
                };
                let desc = one_line(&choice.description);
                let label = if desc.is_empty() {
                    format!("{prefix}{}", one_line(&choice.label))
                } else {
                    format!("{prefix}{} · {desc}", one_line(&choice.label))
                };
                lines.push(Line::styled(truncate_to_width(&label, w), style));
            }
            if Self::allows_custom(q) {
                let active = self.selected == q.options.len();
                let marker = if active { "›" } else { " " };
                let style = if active {
                    theme.selected()
                } else {
                    theme.dim()
                };
                lines.push(Line::styled(
                    format!("{marker} {}. Type your own answer…", q.options.len() + 1),
                    style,
                ));
            }
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
        }

        if let Some(err) = &self.error_hint {
            frame.render_widget(Paragraph::new(err.as_str()).style(theme.error()), err_area);
        }
        let hint = if self.custom_mode {
            if q.options.is_empty() {
                "Enter submit · Esc defer (draft kept)"
            } else {
                "Enter submit · Esc back to choices"
            }
        } else if q.multi_select {
            "↑↓ move · Space toggle · Enter confirm · Esc defer"
        } else {
            "↑↓ select · 1-N choose · Enter confirm · Esc defer"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }
}

pub struct ThreadPickerOverlay {
    threads: Vec<Thread>,
    active_id: Option<String>,
    query: String,
    selected: usize,
}

impl ThreadPickerOverlay {
    pub fn new(threads: Vec<Thread>, active_id: Option<String>) -> Self {
        let selected = active_id
            .as_ref()
            .and_then(|id| threads.iter().position(|t| &t.thread_id == id))
            .unwrap_or(0);
        Self {
            threads,
            active_id,
            query: String::new(),
            selected,
        }
    }

    pub fn filtered(&self) -> Vec<&Thread> {
        let needle = self.query.trim().to_ascii_lowercase();
        self.threads
            .iter()
            .filter(|t| {
                if needle.is_empty() {
                    return true;
                }
                t.title.to_ascii_lowercase().contains(&needle)
                    || t.status.to_ascii_lowercase().contains(&needle)
                    || t.model
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains(&needle))
                    || t.branch
                        .as_deref()
                        .is_some_and(|b| b.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    pub fn desired_height(&self, max_height: u16) -> u16 {
        let visible_rows = self.threads.len().clamp(1, 8);
        // border (2) + filter row (1) + rows + hint (1)
        ((4 + visible_rows) as u16).clamp(6, max_height.max(6))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<String> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let matches = self.filtered();
        match key.code {
            KeyCode::Up => {
                if !matches.is_empty() {
                    self.selected = if self.selected == 0 {
                        matches.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Down => {
                if !matches.is_empty() {
                    self.selected = (self.selected + 1) % matches.len();
                }
                OverlayOutcome::Continue
            }
            KeyCode::Backspace => {
                self.query.pop();
                let count = self.filtered().len();
                self.selected = if count == 0 {
                    0
                } else {
                    self.selected.min(count - 1)
                };
                OverlayOutcome::Continue
            }
            KeyCode::Char('c') if ctrl => OverlayOutcome::Cancel,
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.query.push(c);
                self.selected = 0;
                OverlayOutcome::Continue
            }
            KeyCode::Enter => {
                if let Some(thread) = matches.get(self.selected) {
                    OverlayOutcome::Submit(thread.thread_id.clone())
                } else {
                    OverlayOutcome::Cancel
                }
            }
            KeyCode::Esc => OverlayOutcome::Cancel,
            _ => OverlayOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let matches = self.filtered();
        let title = format!(" Switch thread ({}/{}) ", matches.len(), self.threads.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(title, theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width == 0 {
            return;
        }

        let [filter_area, list_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        let filter_line = if self.query.is_empty() {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::styled("Type to filter threads…", theme.dim()),
            ])
        } else {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::raw(self.query.clone()),
            ])
        };
        frame.render_widget(Paragraph::new(filter_line), filter_area);

        if matches.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled("  No matching threads.", theme.dim())),
                list_area,
            );
        } else {
            let max_rows = list_area.height as usize;
            let start = self.selected.saturating_sub(max_rows.saturating_sub(1));
            let w = list_area.width as usize;
            let rows: Vec<Line<'static>> = matches
                .iter()
                .enumerate()
                .skip(start)
                .take(max_rows)
                .map(|(idx, thread)| {
                    let is_sel = idx == self.selected;
                    let is_active = self.active_id.as_deref() == Some(thread.thread_id.as_str());
                    let glyph = if is_active {
                        "●"
                    } else {
                        match thread.status.as_str() {
                            "running" | "queued" => "◐",
                            "waiting" => "▲",
                            _ => "○",
                        }
                    };
                    let right = match &thread.model {
                        Some(m) => format!("{} · {}", m, one_line(&thread.status)),
                        None => one_line(&thread.status),
                    };
                    let right_w = display_width(&right);
                    let marker = if is_sel { "› " } else { "  " };
                    let left_max = w.saturating_sub(right_w + 5);
                    let left_text = format!(
                        "{marker}{glyph} {}",
                        truncate_to_width(&one_line(&thread.title), left_max)
                    );
                    let pad = w.saturating_sub(display_width(&left_text) + right_w);
                    if is_sel {
                        Line::styled(
                            format!("{left_text}{}{right}", " ".repeat(pad)),
                            theme.selected(),
                        )
                    } else {
                        Line::from(vec![
                            Span::styled(
                                format!("{marker}{glyph} "),
                                if is_active {
                                    theme.accent_bold()
                                } else {
                                    theme.badge(&thread.status)
                                },
                            ),
                            Span::raw(truncate_to_width(&one_line(&thread.title), left_max)),
                            Span::raw(" ".repeat(pad)),
                            Span::styled(right, theme.badge(&thread.status)),
                        ])
                    }
                })
                .collect();
            frame.render_widget(Paragraph::new(rows), list_area);
        }

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓ select · type filter · Enter switch · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

pub struct ProjectPickerOverlay {
    projects: Vec<Project>,
    current_root: Option<String>,
    cwd: String,
    offer_register_cwd: bool,
    query: String,
    selected: usize,
}

enum PickerRow<'a> {
    RegisterCwd,
    Existing(&'a Project),
}

impl ProjectPickerOverlay {
    pub fn new(
        projects: Vec<Project>,
        current_root: Option<String>,
        cwd: String,
        offer_register_cwd: bool,
    ) -> Self {
        Self {
            projects,
            current_root,
            cwd,
            offer_register_cwd,
            query: String::new(),
            selected: 0,
        }
    }

    fn rows(&self) -> Vec<PickerRow<'_>> {
        let needle = self.query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        if self.offer_register_cwd
            && (needle.is_empty()
                || "register current folder".contains(&needle)
                || self.cwd.to_ascii_lowercase().contains(&needle))
        {
            out.push(PickerRow::RegisterCwd);
        }
        for project in &self.projects {
            if needle.is_empty()
                || project.title.to_ascii_lowercase().contains(&needle)
                || project
                    .workspace_root
                    .to_ascii_lowercase()
                    .contains(&needle)
            {
                out.push(PickerRow::Existing(project));
            }
        }
        out
    }

    pub fn desired_height(&self, max_height: u16) -> u16 {
        let total = self.projects.len() + usize::from(self.offer_register_cwd);
        let visible = total.clamp(1, 8);
        ((4 + visible) as u16).clamp(6, max_height.max(6))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<ProjectChoice> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let rows = self.rows();
        match key.code {
            KeyCode::Up => {
                if !rows.is_empty() {
                    self.selected = if self.selected == 0 {
                        rows.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Down => {
                if !rows.is_empty() {
                    self.selected = (self.selected + 1) % rows.len();
                }
                OverlayOutcome::Continue
            }
            KeyCode::Backspace => {
                self.query.pop();
                let count = self.rows().len();
                self.selected = if count == 0 {
                    0
                } else {
                    self.selected.min(count - 1)
                };
                OverlayOutcome::Continue
            }
            KeyCode::Char('c') if ctrl => OverlayOutcome::Cancel,
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.query.push(c);
                self.selected = 0;
                OverlayOutcome::Continue
            }
            KeyCode::Enter => match rows.get(self.selected) {
                Some(PickerRow::RegisterCwd) => OverlayOutcome::Submit(ProjectChoice::RegisterCwd),
                Some(PickerRow::Existing(p)) => {
                    OverlayOutcome::Submit(ProjectChoice::Open(p.workspace_root.clone()))
                }
                None => OverlayOutcome::Cancel,
            },
            KeyCode::Esc => OverlayOutcome::Cancel,
            _ => OverlayOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let rows = self.rows();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(
                format!(" Select project ({}) ", rows.len()),
                theme.accent_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width == 0 {
            return;
        }

        let [filter_area, list_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        let filter_line = if self.query.is_empty() {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::styled("Type to filter projects…", theme.dim()),
            ])
        } else {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::raw(self.query.clone()),
            ])
        };
        frame.render_widget(Paragraph::new(filter_line), filter_area);

        if rows.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "  No projects found. Use /add-project or /project <path>.",
                    theme.dim(),
                )),
                list_area,
            );
        } else {
            let max_rows = list_area.height as usize;
            let start = self.selected.saturating_sub(max_rows.saturating_sub(1));
            let w = list_area.width as usize;
            let rendered: Vec<Line<'static>> = rows
                .iter()
                .enumerate()
                .skip(start)
                .take(max_rows)
                .map(|(idx, row)| {
                    let is_sel = idx == self.selected;
                    let marker = if is_sel { "› " } else { "  " };
                    match row {
                        PickerRow::RegisterCwd => {
                            let label = format!(
                                "{marker}+ Register & open current folder ({})",
                                shorten_path(&self.cwd)
                            );
                            let style = if is_sel {
                                theme.selected()
                            } else {
                                theme.accent()
                            };
                            Line::styled(truncate_to_width(&label, w), style)
                        }
                        PickerRow::Existing(p) => {
                            let is_current =
                                self.current_root.as_deref() == Some(p.workspace_root.as_str());
                            let glyph = if is_current { "● " } else { "○ " };
                            let path_str = shorten_path(&p.workspace_root);
                            let line = format!("{marker}{glyph}{}  {path_str}", one_line(&p.title));
                            if is_sel {
                                Line::styled(truncate_to_width(&line, w), theme.selected())
                            } else {
                                Line::from(vec![
                                    Span::styled(
                                        format!("{marker}{glyph}"),
                                        if is_current {
                                            theme.accent_bold()
                                        } else {
                                            theme.dim()
                                        },
                                    ),
                                    Span::raw(one_line(&p.title)),
                                    Span::styled(format!("  {path_str}"), theme.dim()),
                                ])
                            }
                        }
                    }
                })
                .collect();
            frame.render_widget(Paragraph::new(rendered), list_area);
        }

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓ select · type filter · Enter open · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

struct CatalogChoice {
    key: String,
    name: String,
    label: String,
    description: String,
    detail: String,
}

pub struct CatalogPickerOverlay {
    choices: Vec<CatalogChoice>,
    title: &'static str,
    action: &'static str,
    query: String,
    selected: usize,
}

impl CatalogPickerOverlay {
    pub fn skills(skills: Vec<Skill>) -> Self {
        let choices = skills
            .into_iter()
            .map(|skill| {
                let tag = if skill.scope == "repo" { " [repo]" } else { "" };
                CatalogChoice {
                    label: format!("${}{tag}", skill.name),
                    key: skill.name.clone(),
                    name: skill.name,
                    description: skill.description,
                    detail: skill.scope,
                }
            })
            .collect();
        Self::new(choices, "Skills", "insert $skill", None)
    }

    pub fn models(models: &[ModelChoice], current: Option<&str>) -> Self {
        let choices = models
            .iter()
            .map(|model| CatalogChoice {
                key: model.qualified_name(),
                name: model.slug.clone(),
                label: model.name.clone(),
                description: format!("{} · {}", model.provider_name, model.slug),
                detail: model.instance_id.clone(),
            })
            .collect();
        Self::new(choices, "Models", "select model", current)
    }

    fn new(
        choices: Vec<CatalogChoice>,
        title: &'static str,
        action: &'static str,
        current: Option<&str>,
    ) -> Self {
        let selected = choices
            .iter()
            .position(|entry| Some(entry.key.as_str()) == current)
            .unwrap_or(0);
        Self {
            choices,
            title,
            action,
            query: String::new(),
            selected,
        }
    }

    fn filtered(&self) -> Vec<&CatalogChoice> {
        let needle = self.query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.choices.iter().collect();
        }
        let mut ranked: Vec<(u8, &CatalogChoice)> = self
            .choices
            .iter()
            .filter_map(|s| {
                let name = s.name.to_ascii_lowercase();
                if name == needle {
                    Some((0, s))
                } else if name.starts_with(&needle) {
                    Some((1, s))
                } else if name.contains(&needle) {
                    Some((2, s))
                } else if s.description.to_ascii_lowercase().contains(&needle)
                    || s.detail.to_ascii_lowercase().contains(&needle)
                    || s.label.to_ascii_lowercase().contains(&needle)
                {
                    Some((3, s))
                } else {
                    None
                }
            })
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name.cmp(&b.1.name)));
        ranked.into_iter().map(|(_, s)| s).collect()
    }

    pub fn desired_height(&self, max_height: u16) -> u16 {
        let visible = self.choices.len().clamp(1, 8);
        ((4 + visible) as u16).clamp(6, max_height.max(6))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OverlayOutcome<String> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let matches = self.filtered();
        match key.code {
            KeyCode::Up => {
                if !matches.is_empty() {
                    self.selected = if self.selected == 0 {
                        matches.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                OverlayOutcome::Continue
            }
            KeyCode::Down => {
                if !matches.is_empty() {
                    self.selected = (self.selected + 1) % matches.len();
                }
                OverlayOutcome::Continue
            }
            KeyCode::Backspace => {
                self.query.pop();
                let count = self.filtered().len();
                self.selected = if count == 0 {
                    0
                } else {
                    self.selected.min(count - 1)
                };
                OverlayOutcome::Continue
            }
            KeyCode::Char('c') if ctrl => OverlayOutcome::Cancel,
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.query.push(c);
                self.selected = 0;
                OverlayOutcome::Continue
            }
            KeyCode::Enter => {
                if let Some(skill) = matches.get(self.selected) {
                    OverlayOutcome::Submit(skill.key.clone())
                } else {
                    OverlayOutcome::Cancel
                }
            }
            KeyCode::Esc => OverlayOutcome::Cancel,
            _ => OverlayOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let matches = self.filtered();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(
                format!(
                    " {} ({}/{}) ",
                    self.title,
                    matches.len(),
                    self.choices.len()
                ),
                theme.accent_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width == 0 {
            return;
        }

        let [filter_area, list_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        let filter_line = if self.query.is_empty() {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::styled("Type to filter…", theme.dim()),
            ])
        } else {
            Line::from(vec![
                Span::styled("› ", theme.accent_bold()),
                Span::raw(self.query.clone()),
            ])
        };
        frame.render_widget(Paragraph::new(filter_line), filter_area);

        if matches.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled("  No matches.", theme.dim())),
                list_area,
            );
        } else {
            let max_rows = list_area.height as usize;
            let start = self.selected.saturating_sub(max_rows.saturating_sub(1));
            let w = list_area.width as usize;
            let rows: Vec<Line<'static>> = matches
                .iter()
                .enumerate()
                .skip(start)
                .take(max_rows)
                .map(|(idx, skill)| {
                    let is_sel = idx == self.selected;
                    let marker = if is_sel { "› " } else { "  " };
                    let name_col = &skill.label;
                    if is_sel {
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
                .collect();
            frame.render_widget(Paragraph::new(rows), list_area);
        }

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                &format!(
                    "↑↓ select · type filter · Enter {} · Esc cancel",
                    self.action
                ),
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

struct AltScreenGuard;

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub struct ActivityInspector;

impl ActivityInspector {
    pub fn run(
        title: &str,
        items: &[ActivityItem],
        project_root: &str,
        theme: Theme,
    ) -> io::Result<()> {
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0)
        )?;
        let _guard = AltScreenGuard;
        let size = ratatui::crossterm::terminal::size()?;
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, size.0, size.1)),
            },
        )?;
        terminal.clear()?;

        let lines = build_activity_lines(items, project_root, theme);
        let mut scroll: u16 = 0;
        let mut dirty = true;

        loop {
            let cur_size = ratatui::crossterm::terminal::size()?;
            if cur_size != terminal.size()?.into() {
                terminal = Terminal::with_options(
                    CrosstermBackend::new(io::stdout()),
                    TerminalOptions {
                        viewport: Viewport::Fixed(Rect::new(0, 0, cur_size.0, cur_size.1)),
                    },
                )?;
                terminal.clear()?;
                dirty = true;
            }

            if dirty {
                terminal.draw(|frame| {
                    let area = frame.area();
                    if area.height < 3 || area.width == 0 {
                        return;
                    }
                    let [header_area, body_area, footer_area] = Layout::vertical([
                        Constraint::Length(1),
                        Constraint::Min(1),
                        Constraint::Length(1),
                    ])
                    .areas(area);

                    let header = format!(
                        "🐧 Penguins · Activity — {} ({} items)",
                        one_line(title),
                        items.len()
                    );
                    frame.render_widget(
                        Paragraph::new(truncate_to_width(&header, header_area.width as usize))
                            .style(theme.accent_bold()),
                        header_area,
                    );

                    let block = Block::default()
                        .borders(Borders::TOP | Borders::BOTTOM)
                        .border_style(theme.border());
                    let inner = block.inner(body_area);
                    frame.render_widget(block, body_area);

                    let max_scroll = lines.len().saturating_sub(inner.height as usize) as u16;
                    scroll = scroll.min(max_scroll);

                    frame.render_widget(
                        Paragraph::new(lines.clone())
                            .wrap(Wrap { trim: false })
                            .scroll((scroll, 0)),
                        inner,
                    );

                    frame.render_widget(
                        Paragraph::new(truncate_to_width(
                            "↑↓ / j k scroll · PgUp/PgDn page · g/G top/bottom · Esc / q / Ctrl+O close",
                            footer_area.width as usize,
                        ))
                        .style(theme.dim()),
                        footer_area,
                    );
                })?;
                dirty = false;
            }

            if !event::poll(Duration::from_millis(80))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => break,
                        KeyCode::Char('o') | KeyCode::Char('c') if ctrl => break,
                        KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                        KeyCode::PageUp => scroll = scroll.saturating_sub(12),
                        KeyCode::PageDown => scroll = scroll.saturating_add(12),
                        KeyCode::Char('u') if ctrl => scroll = scroll.saturating_sub(12),
                        KeyCode::Char('d') if ctrl => scroll = scroll.saturating_add(12),
                        KeyCode::Home | KeyCode::Char('g') => scroll = 0,
                        KeyCode::End | KeyCode::Char('G') => scroll = u16::MAX,
                        _ => continue,
                    }
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
        Ok(())
    }
}

fn build_activity_lines(
    items: &[ActivityItem],
    project_root: &str,
    theme: Theme,
) -> Vec<Line<'static>> {
    if items.is_empty() {
        return vec![
            Line::raw(""),
            Line::from(vec![Span::styled(
                "  No tool calls, commands, or edits recorded for this thread yet.",
                theme.dim(),
            )]),
        ];
    }

    let mut out = Vec::new();
    for item in items {
        let (glyph, glyph_style) = match item.status.as_str() {
            "failed" => ("✗", theme.error()),
            "running" => ("◐", theme.accent()),
            _ => ("✓", theme.success()),
        };
        match &item.kind {
            ActivityKind::Command { command, exit_code } => {
                let mut spans = vec![
                    Span::styled(format!(" {glyph} "), glyph_style),
                    Span::styled("Ran ", theme.bold()),
                    Span::raw(command.clone()),
                ];
                if let Some(code) = exit_code {
                    let style = if *code == 0 {
                        theme.dim()
                    } else {
                        theme.error()
                    };
                    spans.push(Span::styled(format!("  [exit {code}]"), style));
                }
                out.push(Line::from(spans));
            }
            ActivityKind::FileChange { verb, paths } => {
                let rels: Vec<String> = paths
                    .iter()
                    .map(|p| relative_path(p, project_root))
                    .collect();
                out.push(Line::from(vec![
                    Span::styled(format!(" {glyph} "), glyph_style),
                    Span::styled(format!("{verb} "), theme.bold()),
                    Span::styled(rels.join(", "), theme.accent()),
                ]));
            }
            ActivityKind::Reasoning { text } => {
                out.push(Line::from(vec![
                    Span::styled(" · ", theme.dim()),
                    Span::styled("Thinking: ", theme.italic_dim()),
                    Span::styled(text.clone(), theme.dim()),
                ]));
            }
            ActivityKind::WebSearch { query } => {
                out.push(Line::from(vec![
                    Span::styled(format!(" {glyph} "), glyph_style),
                    Span::styled("Searched ", theme.bold()),
                    Span::raw(query.clone()),
                ]));
            }
            ActivityKind::Tool { name } => {
                out.push(Line::from(vec![
                    Span::styled(format!(" {glyph} "), glyph_style),
                    Span::styled("Tool ", theme.bold()),
                    Span::raw(name.clone()),
                ]));
            }
            ActivityKind::Subagent { title, progress } => {
                let mut spans = vec![
                    Span::styled(format!(" {glyph} "), glyph_style),
                    Span::styled("Agent ", theme.bold()),
                    Span::raw(title.clone()),
                ];
                if let Some(p) = progress {
                    spans.push(Span::styled(format!(" · {p}"), theme.dim()));
                }
                out.push(Line::from(spans));
            }
            ActivityKind::Error { message } => {
                out.push(Line::from(vec![
                    Span::styled(" ■ ", theme.error()),
                    Span::styled(one_line(message), theme.error()),
                ]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::requests::Choice;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn retry_overlay_requires_selecting_the_retry_option() {
        let request = Request::UserInputRequest {
            id: "question".into(),
            questions: vec![],
        };
        let mut overlay = Overlay::retry_request(&request);
        assert!(matches!(
            overlay.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Cancel
        ));
        assert!(matches!(
            overlay.handle_key(key(KeyCode::Char('2'))),
            OverlayOutcome::Submit(OverlayResult::RetryResponse)
        ));
    }

    #[test]
    fn approval_overlay_handles_arrows_digits_and_esc() {
        let mut ov = ApprovalOverlay::new("command".into(), Some("Run tests?".into()), None, None);
        assert_eq!(ov.handle_key(key(KeyCode::Down)), OverlayOutcome::Continue);
        assert_eq!(
            ov.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Submit(Response::Decision("decline".into()))
        );
        assert_eq!(
            ov.handle_key(key(KeyCode::Char('1'))),
            OverlayOutcome::Submit(Response::Decision("accept".into()))
        );
        assert_eq!(ov.handle_key(key(KeyCode::Esc)), OverlayOutcome::Cancel);
    }

    #[test]
    fn question_overlay_supports_multi_select_and_custom_answers() {
        let questions = vec![
            Question {
                id: "q1".into(),
                header: "Features".into(),
                question: "Select features".into(),
                options: vec![
                    Choice {
                        label: "A".into(),
                        description: "First".into(),
                        value: Some("a".into()),
                    },
                    Choice {
                        label: "B".into(),
                        description: "Second".into(),
                        value: Some("b".into()),
                    },
                ],
                initial_answer: None,
                multi_select: true,
                allow_custom_answer: Some(false),
                required: Some(true),
            },
            Question {
                id: "q2".into(),
                header: "Notes".into(),
                question: "Any notes?".into(),
                options: Vec::new(),
                initial_answer: None,
                multi_select: false,
                allow_custom_answer: Some(true),
                required: Some(true),
            },
        ];
        let mut ov = QuestionOverlay::new(questions);
        assert_eq!(
            ov.handle_key(key(KeyCode::Char(' '))),
            OverlayOutcome::Continue
        );
        assert_eq!(ov.handle_key(key(KeyCode::Down)), OverlayOutcome::Continue);
        assert_eq!(
            ov.handle_key(key(KeyCode::Char(' '))),
            OverlayOutcome::Continue
        );
        // Advance from q1 -> q2
        assert_eq!(ov.handle_key(key(KeyCode::Enter)), OverlayOutcome::Continue);
        // Type custom note on q2
        assert_eq!(
            ov.handle_key(key(KeyCode::Char('o'))),
            OverlayOutcome::Continue
        );
        assert_eq!(
            ov.handle_key(key(KeyCode::Char('k'))),
            OverlayOutcome::Continue
        );
        let res = ov.handle_key(key(KeyCode::Enter));
        let mut expected = Map::new();
        expected.insert("q1".into(), json!(["a", "b"]));
        expected.insert("q2".into(), json!("ok"));
        assert_eq!(res, OverlayOutcome::Submit(Response::Answers(expected)));
    }

    #[test]
    fn thread_and_project_pickers_filter_and_select() {
        let t1 = Thread {
            thread_id: "t1".into(),
            title: "Build UI".into(),
            status: "running".into(),
            active_run_id: Some("r1".into()),
            project_id: None,
            provider_instance_id: None,
            model: Some("gpt-6.2-sol".into()),
            runtime_mode: None,
            interaction_mode: None,
            branch: None,
        };
        let t2 = Thread {
            thread_id: "t2".into(),
            title: "Fix tests".into(),
            status: "completed".into(),
            active_run_id: None,
            project_id: None,
            provider_instance_id: None,
            model: None,
            runtime_mode: None,
            interaction_mode: None,
            branch: None,
        };
        let mut tp = ThreadPickerOverlay::new(vec![t1, t2], None);
        assert_eq!(
            tp.handle_key(key(KeyCode::Char('f'))),
            OverlayOutcome::Continue
        );
        assert_eq!(
            tp.handle_key(key(KeyCode::Char('i'))),
            OverlayOutcome::Continue
        );
        assert_eq!(
            tp.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Submit("t2".into())
        );

        let mut pp = ProjectPickerOverlay::new(
            vec![Project {
                id: "p1".into(),
                title: "Penguins".into(),
                workspace_root: "/dev/Penguins".into(),
                archived_at: None,
            }],
            None,
            "/dev/Unknown".into(),
            true,
        );
        assert_eq!(
            pp.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Submit(ProjectChoice::RegisterCwd)
        );
        assert_eq!(pp.handle_key(key(KeyCode::Down)), OverlayOutcome::Continue);
        assert_eq!(
            pp.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Submit(ProjectChoice::Open("/dev/Penguins".into()))
        );

        let mut sp = CatalogPickerOverlay::skills(vec![
            Skill {
                name: "plan".into(),
                description: "Planning workflow".into(),
                scope: "user".into(),
                path: "/plan/SKILL.md".into(),
            },
            Skill {
                name: "local-skill".into(),
                description: "Workspace helper".into(),
                scope: "repo".into(),
                path: "/repo/.agents/skills/local-skill/SKILL.md".into(),
            },
        ]);
        assert_eq!(
            sp.handle_key(key(KeyCode::Char('l'))),
            OverlayOutcome::Continue
        );
        assert_eq!(
            sp.handle_key(key(KeyCode::Char('o'))),
            OverlayOutcome::Continue
        );
        assert_eq!(
            sp.handle_key(key(KeyCode::Enter)),
            OverlayOutcome::Submit("local-skill".into())
        );
    }
}
