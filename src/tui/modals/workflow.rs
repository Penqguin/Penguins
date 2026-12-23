//! Scrollable `/workflows` modal with explicit confirmation for mutations (L4, ADR-0016).

use super::{ModalOutcome, ModalResult};
use crate::env::capabilities::EnvironmentCapabilities;
use crate::env::local_cli::workflows::WorkflowOperation;
use crate::one_line;
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use std::cell::Cell;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkflowModalAction {
    ConfirmMutation(WorkflowOperation),
    Refresh(WorkflowOperation),
    LoadMore { before: String },
    CancelPending,
}

enum WorkflowModalState {
    Loading {
        label: String,
    },
    Lines {
        title: String,
        lines: Vec<String>,
        refresh_op: Option<WorkflowOperation>,
        next_before: Option<String>,
        unconfirmed: bool,
    },
    Error {
        message: String,
        unconfirmed: bool,
        refresh_op: Option<WorkflowOperation>,
    },
    Confirm {
        operation: WorkflowOperation,
        summary_lines: Vec<String>,
        warning: String,
        stale_warning: Option<String>,
    },
}

pub struct WorkflowModal {
    pub env_id: String,
    capabilities: EnvironmentCapabilities,
    state: WorkflowModalState,
    active_job_id: Option<u64>,
    scroll: usize,
    last_max_scroll: Cell<usize>,
    last_page_height: Cell<usize>,
}

impl WorkflowModal {
    pub fn loading(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        label: impl Into<String>,
    ) -> Self {
        Self {
            env_id,
            capabilities,
            state: WorkflowModalState::Loading {
                label: label.into(),
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn confirm(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        operation: WorkflowOperation,
        summary_lines: Vec<String>,
        warning: impl Into<String>,
        stale_warning: Option<String>,
    ) -> Self {
        Self {
            env_id,
            capabilities,
            state: WorkflowModalState::Confirm {
                operation,
                summary_lines,
                warning: warning.into(),
                stale_warning,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn error(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        message: impl Into<String>,
    ) -> Self {
        Self {
            env_id,
            capabilities,
            state: WorkflowModalState::Error {
                message: message.into(),
                unconfirmed: false,
                refresh_op: None,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn active_job_id(&self) -> Option<u64> {
        self.active_job_id
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    pub fn is_confirming(&self) -> bool {
        matches!(self.state, WorkflowModalState::Confirm { .. })
    }

    pub fn set_capabilities(&mut self, capabilities: EnvironmentCapabilities) {
        self.capabilities = capabilities;
    }

    pub fn set_loading(&mut self, job_id: Option<u64>, label: impl Into<String>) {
        self.active_job_id = job_id;
        self.state = WorkflowModalState::Loading {
            label: label.into(),
        };
        self.scroll = 0;
    }

    pub fn set_confirm(
        &mut self,
        operation: WorkflowOperation,
        summary_lines: Vec<String>,
        warning: impl Into<String>,
        stale_warning: Option<String>,
    ) {
        self.active_job_id = None;
        self.state = WorkflowModalState::Confirm {
            operation,
            summary_lines,
            warning: warning.into(),
            stale_warning,
        };
        self.scroll = 0;
    }

    pub fn set_lines(
        &mut self,
        title: impl Into<String>,
        lines: Vec<String>,
        refresh_op: Option<WorkflowOperation>,
        unconfirmed: bool,
    ) {
        let next_before = lines.iter().find_map(|line| {
            line.split("--before ")
                .nth(1)
                .and_then(|tail| tail.split(|c: char| c.is_whitespace() || c == ')').next())
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned)
        });
        self.active_job_id = None;
        self.state = WorkflowModalState::Lines {
            title: title.into(),
            lines,
            refresh_op,
            next_before,
            unconfirmed,
        };
        self.scroll = 0;
    }

    pub fn set_error(
        &mut self,
        message: impl Into<String>,
        unconfirmed: bool,
        refresh_op: Option<WorkflowOperation>,
    ) {
        self.active_job_id = None;
        self.state = WorkflowModalState::Error {
            message: message.into(),
            unconfirmed,
            refresh_op,
        };
        self.scroll = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Char('c') if ctrl) {
            return ModalOutcome::Cancel;
        }
        if let WorkflowModalState::Confirm { operation, .. } = &self.state {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    ModalOutcome::Submit(ModalResult::WorkflowAction(
                        WorkflowModalAction::CancelPending,
                    ))
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let op = operation.clone();
                    self.set_loading(None, format!("Running {}...", op.label()));
                    ModalOutcome::Submit(ModalResult::WorkflowAction(
                        WorkflowModalAction::ConfirmMutation(op),
                    ))
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scroll_by(1);
                    ModalOutcome::Continue
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.scroll = self.scroll.saturating_sub(1);
                    ModalOutcome::Continue
                }
                KeyCode::PageDown => {
                    self.scroll_by(self.last_page_height.get().max(1));
                    ModalOutcome::Continue
                }
                KeyCode::PageUp => {
                    self.scroll = self
                        .scroll
                        .saturating_sub(self.last_page_height.get().max(1));
                    ModalOutcome::Continue
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.scroll = 0;
                    ModalOutcome::Continue
                }
                KeyCode::End | KeyCode::Char('G') => {
                    self.scroll = self.last_max_scroll.get();
                    ModalOutcome::Continue
                }
                _ => ModalOutcome::Continue,
            };
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ModalOutcome::Cancel,
            KeyCode::Char('r') => {
                let refresh = match &self.state {
                    WorkflowModalState::Lines { refresh_op, .. }
                    | WorkflowModalState::Error { refresh_op, .. } => refresh_op.clone(),
                    _ => None,
                };
                if let Some(op) = refresh {
                    self.set_loading(None, format!("Refreshing {}...", op.label()));
                    ModalOutcome::Submit(ModalResult::WorkflowAction(WorkflowModalAction::Refresh(
                        op,
                    )))
                } else {
                    ModalOutcome::Continue
                }
            }
            KeyCode::Char('n') => {
                if let WorkflowModalState::Lines {
                    next_before: Some(before),
                    ..
                } = &self.state
                {
                    let cursor = before.clone();
                    self.set_loading(None, "Loading older workflow runs...");
                    ModalOutcome::Submit(ModalResult::WorkflowAction(
                        WorkflowModalAction::LoadMore { before: cursor },
                    ))
                } else {
                    ModalOutcome::Continue
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_by(1);
                ModalOutcome::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                ModalOutcome::Continue
            }
            KeyCode::PageDown => {
                self.scroll_by(self.last_page_height.get().max(1));
                ModalOutcome::Continue
            }
            KeyCode::PageUp => {
                self.scroll = self
                    .scroll
                    .saturating_sub(self.last_page_height.get().max(1));
                ModalOutcome::Continue
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                ModalOutcome::Continue
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.last_max_scroll.get();
                ModalOutcome::Continue
            }
            _ => ModalOutcome::Continue,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, _popup: Rect) -> ModalOutcome {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
            _ => {}
        }
        ModalOutcome::Continue
    }

    fn scroll_by(&mut self, delta: usize) {
        let max_scroll = self.last_max_scroll.get();
        let next = self.scroll.saturating_add(delta);
        self.scroll = if max_scroll == 0 {
            next
        } else {
            next.min(max_scroll)
        };
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let is_confirm = matches!(self.state, WorkflowModalState::Confirm { .. });
        let subtitle = match &self.state {
            WorkflowModalState::Lines { title, .. } => format!(" Workflows: {} ", one_line(title)),
            WorkflowModalState::Confirm { operation, .. } => {
                format!(" Confirm {} ", one_line(&operation.label()))
            }
            _ => format!(" Workflows ({}) ", one_line(&self.env_id)),
        };
        let border_style = if is_confirm {
            theme.warning()
        } else {
            theme.accent()
        };
        let title_style = if is_confirm {
            theme.warning_bold()
        } else {
            theme.accent_bold()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(border_style)
            .title(Span::styled(subtitle, title_style));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 12 {
            return;
        }

        let has_mismatch = self.capabilities.version_mismatch;
        let [banner_area, body_area, hint_area] = Layout::vertical([
            Constraint::Length(u16::from(has_mismatch)),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        if has_mismatch && let Some(banner) = self.capabilities.mismatch_banner() {
            frame.render_widget(
                Paragraph::new(truncate_to_width(&banner, banner_area.width as usize))
                    .style(theme.warning_bold()),
                banner_area,
            );
        }

        let lines = self.build_body_lines(body_area.width as usize, theme);
        let view_h = body_area.height as usize;
        let max_scroll = lines.len().saturating_sub(view_h);
        self.last_max_scroll.set(max_scroll);
        self.last_page_height.set(view_h.max(1));
        let visible: Vec<Line<'static>> = lines
            .into_iter()
            .skip(self.scroll.min(max_scroll))
            .take(view_h)
            .collect();
        frame.render_widget(Paragraph::new(visible), body_area);

        let hint = match &self.state {
            WorkflowModalState::Confirm { .. } => "y/Enter confirm once · n/Esc cancel",
            WorkflowModalState::Lines {
                refresh_op,
                next_before,
                ..
            } => match (refresh_op.is_some(), next_before.is_some()) {
                (true, true) => "↑↓ scroll · n older · r refresh · Esc close",
                (true, false) => "↑↓ scroll · r refresh · Esc close",
                (false, true) => "↑↓ scroll · n older · Esc close",
                (false, false) => "↑↓ scroll · Esc close",
            },
            WorkflowModalState::Error {
                refresh_op: Some(_),
                ..
            } => "↑↓ scroll · r refresh · Esc close",
            _ => "Esc close",
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }

    fn build_body_lines(&self, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let trunc = |s: &str| truncate_to_width(s, width);
        let mut lines = Vec::new();
        match &self.state {
            WorkflowModalState::Loading { label } => {
                lines.push(Line::styled(trunc(&one_line(label)), theme.accent()));
            }
            WorkflowModalState::Lines {
                lines: content,
                unconfirmed,
                ..
            } => {
                if *unconfirmed {
                    lines.push(Line::styled(
                        trunc("Outcome unconfirmed — do not auto-retry."),
                        theme.warning_bold(),
                    ));
                    lines.push(Line::raw(""));
                }
                if content.is_empty() {
                    lines.push(Line::styled(trunc("No workflow output."), theme.dim()));
                } else {
                    for row in content {
                        for part in wrap_line(&one_line(row), width.max(10)) {
                            lines.push(Line::raw(part));
                        }
                    }
                }
            }
            WorkflowModalState::Error {
                message,
                unconfirmed,
                ..
            } => {
                lines.push(Line::styled(
                    trunc(if *unconfirmed {
                        "Unconfirmed (do not auto-retry):"
                    } else {
                        "Unavailable:"
                    }),
                    theme.warning_bold(),
                ));
                for part in wrap_line(&one_line(message), width.max(10)) {
                    lines.push(Line::raw(part));
                }
            }
            WorkflowModalState::Confirm {
                summary_lines,
                warning,
                stale_warning,
                ..
            } => {
                let wrap_w = width.max(10);
                for part in wrap_line(&format!("Environment: {}", one_line(&self.env_id)), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                for row in summary_lines {
                    for part in wrap_line(&one_line(row), wrap_w) {
                        lines.push(Line::raw(part));
                    }
                }
                lines.push(Line::raw(""));
                if let Some(stale) = stale_warning {
                    for part in wrap_line(&one_line(stale), wrap_w) {
                        lines.push(Line::styled(part, theme.warning_bold()));
                    }
                }
                for part in wrap_line(&one_line(warning), wrap_w) {
                    lines.push(Line::styled(part, theme.warning()));
                }
                for part in wrap_line("Mutations execute once and never auto-retry.", wrap_w) {
                    lines.push(Line::styled(part, theme.dim()));
                }
            }
        }
        lines
    }
}

fn wrap_line(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    textwrap::wrap(text, width)
        .into_iter()
        .map(|s| s.into_owned())
        .collect()
}
