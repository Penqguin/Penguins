use crate::requests::{Choice, Decision, Question, Request, Response, default_decisions};
use crate::theme::{Theme, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui_textarea::{CursorMove, TextArea};
use serde_json::{Map, Value, json};

// ---------------------------------------------------------------------------
// 10. Pending Approval / Question inline card (ADR-0003)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum RequestCardOutcome {
    Continue,
    Submit(Response),
    Retry,
    Defer,
}

pub enum PendingRequestCard {
    Approval {
        request_id: String,
        title: String,
        prompt: Option<String>,
        reason: Option<String>,
        options: Vec<Decision>,
        selected: usize,
    },
    Question {
        request_id: String,
        questions: Vec<Question>,
        step: usize,
        answers: Map<String, Value>,
        selected: usize,
        checked: Vec<bool>,
        custom_mode: bool,
        custom_input: Box<TextArea<'static>>,
        error_hint: Option<String>,
    },
    Retry {
        request_id: String,
        summary: String,
        reason: String,
        selected: usize,
    },
}

impl PendingRequestCard {
    pub fn from_request(request: &Request) -> Self {
        match request {
            Request::ApprovalRequest {
                id,
                kind,
                prompt,
                reason,
                options,
            } => Self::Approval {
                request_id: id.clone(),
                title: format!(" Approval required · {} ", one_line(kind)),
                prompt: prompt.clone(),
                reason: reason.clone(),
                options: options
                    .clone()
                    .filter(|o| !o.is_empty())
                    .unwrap_or_else(default_decisions),
                selected: 0,
            },
            Request::UserInputRequest { id, questions } => {
                let mut card = Self::Question {
                    request_id: id.clone(),
                    questions: questions.clone(),
                    step: 0,
                    answers: Map::new(),
                    selected: 0,
                    checked: Vec::new(),
                    custom_mode: false,
                    custom_input: Box::new(TextArea::default()),
                    error_hint: None,
                };
                card.reset_question_step();
                card
            }
        }
    }

    pub fn retry(request: &Request, reason: String) -> Self {
        Self::Retry {
            request_id: request.id().to_owned(),
            summary: request.summary(),
            reason,
            selected: 1,
        }
    }

    pub fn request_id(&self) -> &str {
        match self {
            Self::Approval { request_id, .. }
            | Self::Question { request_id, .. }
            | Self::Retry { request_id, .. } => request_id,
        }
    }

    fn reset_question_step(&mut self) {
        let Self::Question {
            questions,
            step,
            selected,
            checked,
            custom_mode,
            custom_input,
            error_hint,
            ..
        } = self
        else {
            return;
        };
        *selected = 0;
        *error_hint = None;
        **custom_input = TextArea::default();
        custom_input.set_cursor_line_style(Style::default());
        custom_input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let Some(q) = questions.get(*step).cloned() else {
            checked.clear();
            *custom_mode = false;
            return;
        };
        *checked = vec![false; q.options.len()];
        if let Some(initial) = &q.initial_answer {
            if let Some(pos) = q
                .options
                .iter()
                .position(|c| c.value.as_deref() == Some(initial) || &c.label == initial)
            {
                *selected = pos;
                if q.multi_select {
                    checked[pos] = true;
                }
            } else {
                custom_input.insert_str(terminal_text(initial));
                custom_input.move_cursor(CursorMove::End);
            }
        }
        *custom_mode = q.options.is_empty();
    }

    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        let inner_w = width.saturating_sub(4).max(16) as usize;
        let rows = match self {
            Self::Approval {
                prompt,
                reason,
                options,
                selected,
                ..
            } => {
                let mut detail_rows = 0usize;
                for text in [prompt, reason].into_iter().flatten() {
                    for line in terminal_text(text).split('\n') {
                        detail_rows += textwrap::wrap(line, inner_w).len().max(1);
                    }
                }
                if detail_rows > 0 {
                    detail_rows += 1;
                }
                let warn = usize::from(
                    options
                        .get(*selected)
                        .and_then(|o| o.warning.as_ref())
                        .is_some(),
                );
                2 + detail_rows + options.len() + warn + 1
            }
            Self::Question {
                questions,
                step,
                custom_mode,
                error_hint,
                ..
            } => {
                let Some(q) = questions.get(*step) else {
                    return 5;
                };
                let q_rows: usize = terminal_text(&q.question)
                    .split('\n')
                    .map(|l| textwrap::wrap(l, inner_w).len().max(1))
                    .sum();
                let body = if *custom_mode {
                    2
                } else {
                    (q.options.len() + usize::from(allows_custom(q))).min(8)
                };
                2 + q_rows + 1 + body + usize::from(error_hint.is_some()) + 1
            }
            Self::Retry {
                summary, reason, ..
            } => {
                let s_rows = textwrap::wrap(&one_line(summary), inner_w).len().max(1);
                let r_rows = textwrap::wrap(&one_line(reason), inner_w).len().max(1);
                2 + s_rows + r_rows + 4
            }
        };
        (rows as u16).clamp(5, max_height.max(5))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> RequestCardOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);

        match self {
            Self::Approval {
                options, selected, ..
            } => match key.code {
                KeyCode::Esc => RequestCardOutcome::Defer,
                KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
                KeyCode::Up | KeyCode::Char('k') if !alt_or_ctrl => {
                    if !options.is_empty() {
                        *selected = if *selected == 0 {
                            options.len() - 1
                        } else {
                            *selected - 1
                        };
                    }
                    RequestCardOutcome::Continue
                }
                KeyCode::Down | KeyCode::Char('j') if !alt_or_ctrl => {
                    if !options.is_empty() {
                        *selected = (*selected + 1) % options.len();
                    }
                    RequestCardOutcome::Continue
                }
                KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl => {
                    let idx = (d as usize) - ('1' as usize);
                    if let Some(opt) = options.get(idx) {
                        RequestCardOutcome::Submit(Response::Decision(opt.decision.clone()))
                    } else {
                        RequestCardOutcome::Continue
                    }
                }
                KeyCode::Enter => options
                    .get(*selected)
                    .map(|opt| RequestCardOutcome::Submit(Response::Decision(opt.decision.clone())))
                    .unwrap_or(RequestCardOutcome::Defer),
                _ => RequestCardOutcome::Continue,
            },
            Self::Retry { selected, .. } => match key.code {
                KeyCode::Esc => RequestCardOutcome::Defer,
                KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('k')
                    if !alt_or_ctrl =>
                {
                    *selected = 1 - *selected;
                    RequestCardOutcome::Continue
                }
                KeyCode::Char('1') => RequestCardOutcome::Defer,
                KeyCode::Char('2') => RequestCardOutcome::Retry,
                KeyCode::Enter => {
                    if *selected == 1 {
                        RequestCardOutcome::Retry
                    } else {
                        RequestCardOutcome::Defer
                    }
                }
                _ => RequestCardOutcome::Continue,
            },
            Self::Question { .. } => self.handle_question_key(key),
        }
    }

    fn handle_question_key(&mut self, key: KeyEvent) -> RequestCardOutcome {
        let Self::Question {
            questions,
            step,
            answers,
            selected,
            checked,
            custom_mode,
            custom_input,
            error_hint,
            ..
        } = self
        else {
            return RequestCardOutcome::Continue;
        };
        let Some(q) = questions.get(*step).cloned() else {
            return RequestCardOutcome::Defer;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);

        if *custom_mode {
            match key.code {
                KeyCode::Esc => {
                    if !q.options.is_empty() {
                        *custom_mode = false;
                        *error_hint = None;
                        return RequestCardOutcome::Continue;
                    }
                    return RequestCardOutcome::Defer;
                }
                KeyCode::Char('c') if ctrl => return RequestCardOutcome::Defer,
                KeyCode::Enter => {
                    let raw = custom_input.lines().join("\n");
                    if let Some(val) = q.answer(&raw) {
                        answers.insert(q.id.clone(), val);
                        if *step + 1 < questions.len() {
                            *step += 1;
                            self.reset_question_step();
                            return RequestCardOutcome::Continue;
                        }
                        let completed = std::mem::take(answers);
                        return RequestCardOutcome::Submit(Response::Answers(completed));
                    }
                    *error_hint = Some("Enter an answer before submitting.".into());
                    return RequestCardOutcome::Continue;
                }
                _ => {
                    custom_input.input(key);
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
            }
        }

        let total_rows = q.options.len() + usize::from(allows_custom(&q));
        let custom_idx = allows_custom(&q).then_some(q.options.len());

        match key.code {
            KeyCode::Esc => RequestCardOutcome::Defer,
            KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
            KeyCode::Up | KeyCode::Char('k') if !alt_or_ctrl => {
                if total_rows > 0 {
                    *selected = if *selected == 0 {
                        total_rows - 1
                    } else {
                        *selected - 1
                    };
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Down | KeyCode::Char('j') if !alt_or_ctrl => {
                if total_rows > 0 {
                    *selected = (*selected + 1) % total_rows;
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Char(' ') if q.multi_select && *selected < q.options.len() => {
                checked[*selected] = !checked[*selected];
                *error_hint = None;
                RequestCardOutcome::Continue
            }
            KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl && !q.multi_select => {
                let idx = (d as usize) - ('1' as usize);
                if Some(idx) == custom_idx {
                    *selected = idx;
                    *custom_mode = true;
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
                if let Some(choice) = q.options.get(idx) {
                    let val = json!(choice_value(choice));
                    answers.insert(q.id.clone(), val);
                    if *step + 1 < questions.len() {
                        *step += 1;
                        self.reset_question_step();
                        return RequestCardOutcome::Continue;
                    }
                    let completed = std::mem::take(answers);
                    return RequestCardOutcome::Submit(Response::Answers(completed));
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Enter => {
                if Some(*selected) == custom_idx {
                    *custom_mode = true;
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
                let val = if q.multi_select {
                    let chosen: Vec<&str> = q
                        .options
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| {
                            checked
                                .get(i)
                                .copied()
                                .filter(|&v| v)
                                .map(|_| choice_value(c))
                        })
                        .collect();
                    if chosen.is_empty() && q.required == Some(true) {
                        *error_hint = Some("Press Space to select at least one option.".into());
                        return RequestCardOutcome::Continue;
                    }
                    json!(chosen)
                } else if let Some(choice) = q.options.get(*selected) {
                    json!(choice_value(choice))
                } else {
                    return RequestCardOutcome::Continue;
                };
                answers.insert(q.id.clone(), val);
                if *step + 1 < questions.len() {
                    *step += 1;
                    self.reset_question_step();
                    return RequestCardOutcome::Continue;
                }
                let completed = std::mem::take(answers);
                RequestCardOutcome::Submit(Response::Answers(completed))
            }
            _ => RequestCardOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        frame.render_widget(Clear, area);
        match self {
            Self::Approval {
                title,
                prompt,
                reason,
                options,
                selected,
                ..
            } => {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .border_style(theme.warning())
                    .title(Span::styled(one_line(title), theme.warning_bold()));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                if inner.height == 0 || inner.width == 0 {
                    return;
                }
                let [body_area, hint_area] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
                let mut lines = Vec::new();
                for text in [prompt, reason].into_iter().flatten() {
                    for row in terminal_text(text).split('\n') {
                        lines.push(Line::raw(row.to_owned()));
                    }
                }
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                for (idx, opt) in options.iter().enumerate() {
                    let active = idx == *selected;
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
                if let Some(warning) = options.get(*selected).and_then(|o| o.warning.as_ref()) {
                    lines.push(Line::from(vec![
                        Span::styled("! ", theme.warning_bold()),
                        Span::styled(one_line(warning), theme.warning()),
                    ]));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
                let hint = format!(
                    "↑↓ select · 1-{} choose · Enter confirm · Esc defer (draft kept)",
                    options.len().min(9)
                );
                frame.render_widget(
                    Paragraph::new(truncate_to_width(&hint, hint_area.width as usize))
                        .style(theme.dim()),
                    hint_area,
                );
            }
            Self::Question {
                questions,
                step,
                selected,
                checked,
                custom_mode,
                custom_input,
                error_hint,
                ..
            } => {
                let Some(q) = questions.get(*step) else {
                    return;
                };
                let title = format!(
                    " Question {}/{} · {} ",
                    step + 1,
                    questions.len(),
                    one_line(&q.header)
                );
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
                let q_rows: usize = terminal_text(&q.question)
                    .split('\n')
                    .map(|l| textwrap::wrap(l, inner.width.max(8) as usize).len().max(1))
                    .sum();
                let q_h = (q_rows as u16).min(inner.height.saturating_sub(2)).max(1);
                let [q_area, body_area, hint_area] = Layout::vertical([
                    Constraint::Length(q_h),
                    Constraint::Min(1),
                    Constraint::Length(1),
                ])
                .areas(inner);

                frame.render_widget(
                    Paragraph::new(terminal_text(&q.question)).wrap(Wrap { trim: false }),
                    q_area,
                );

                if *custom_mode {
                    frame.render_widget(custom_input.as_ref(), body_area);
                } else {
                    let mut lines = Vec::new();
                    for (idx, choice) in q.options.iter().enumerate() {
                        let active = idx == *selected;
                        let marker = if active { "› " } else { "  " };
                        let check = if q.multi_select {
                            if checked.get(idx).copied().unwrap_or(false) {
                                "[x] "
                            } else {
                                "[ ] "
                            }
                        } else {
                            ""
                        };
                        let text = if choice.description.is_empty() {
                            format!("{marker}{check}{}. {}", idx + 1, one_line(&choice.label))
                        } else {
                            format!(
                                "{marker}{check}{}. {} — {}",
                                idx + 1,
                                one_line(&choice.label),
                                one_line(&choice.description)
                            )
                        };
                        let style = if active {
                            theme.selected()
                        } else {
                            Style::default()
                        };
                        lines.push(Line::styled(
                            truncate_to_width(&text, body_area.width as usize),
                            style,
                        ));
                    }
                    if allows_custom(q) {
                        let idx = q.options.len();
                        let active = *selected == idx;
                        let marker = if active { "› " } else { "  " };
                        let style = if active {
                            theme.selected()
                        } else {
                            theme.dim()
                        };
                        lines.push(Line::styled(
                            format!("{marker}{}. Other (type custom answer)", idx + 1),
                            style,
                        ));
                    }
                    frame.render_widget(Paragraph::new(lines), body_area);
                }

                let default_hint = if *custom_mode {
                    "Type answer · Enter submit · Esc back/defer (draft kept)"
                } else if q.multi_select {
                    "↑↓ move · Space toggle · Enter submit · Esc defer (draft kept)"
                } else {
                    "↑↓/1-9 choose · Enter confirm · Esc defer (draft kept)"
                };
                let hint_text = error_hint.as_deref().unwrap_or(default_hint);
                let hint_style = if error_hint.is_some() {
                    theme.error()
                } else {
                    theme.dim()
                };
                frame.render_widget(
                    Paragraph::new(truncate_to_width(hint_text, hint_area.width as usize))
                        .style(hint_style),
                    hint_area,
                );
            }
            Self::Retry {
                summary,
                reason,
                selected,
                ..
            } => {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .border_style(theme.warning())
                    .title(Span::styled(" Retry Response ", theme.warning_bold()));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                if inner.height < 3 || inner.width == 0 {
                    return;
                }
                let mut lines = vec![
                    Line::raw(one_line(summary)),
                    Line::styled(one_line(reason), theme.error()),
                    Line::raw(""),
                ];
                for (idx, label) in ["1. Return to draft", "2. Retry saved response"]
                    .iter()
                    .enumerate()
                {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let style = if active {
                        theme.selected()
                    } else {
                        Style::default()
                    };
                    lines.push(Line::styled(format!("{marker}{label}"), style));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
        }
    }
}

fn allows_custom(q: &Question) -> bool {
    q.allow_custom_answer != Some(false)
}

fn choice_value(choice: &Choice) -> &str {
    choice.value.as_deref().unwrap_or(&choice.label)
}
