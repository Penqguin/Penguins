//! Scrollable desktop tools modal for `/git`, `/browser open`, `/settings`, and `/theme` (L5, ADR-0016).

use super::{ModalOutcome, ModalResult};
use crate::env::capabilities::EnvironmentCapabilities;
use crate::env::local_cli::desktop::{DesktopConfirmation, DesktopOperation, ThemeTarget};
use crate::one_line;
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitViewTab {
    Branches,
    Status,
    Diff,
}

impl GitViewTab {
    pub const ALL: [Self; 3] = [Self::Branches, Self::Status, Self::Diff];

    pub fn label(self) -> &'static str {
        match self {
            Self::Branches => "Branches",
            Self::Status => "Status",
            Self::Diff => "Diff",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Branches => Self::Status,
            Self::Status => Self::Diff,
            Self::Diff => Self::Branches,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Branches => Self::Diff,
            Self::Status => Self::Branches,
            Self::Diff => Self::Status,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopToolsAction {
    ConfirmOperation(DesktopOperation),
    SwitchGitTab(GitViewTab),
    Refresh,
    CancelPending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopToolKind {
    Git(GitViewTab),
    BrowserOpen,
    Settings,
    Theme,
}

enum DesktopModalState {
    Loading {
        label: String,
    },
    Lines {
        lines: Vec<String>,
        unconfirmed: bool,
        can_refresh: bool,
    },
    Error {
        message: String,
        unconfirmed: bool,
        can_refresh: bool,
    },
    Confirm {
        operation: DesktopOperation,
        confirmation: DesktopConfirmation,
    },
}

pub struct DesktopToolsModal {
    pub env_id: String,
    pub project_id: Option<String>,
    kind: DesktopToolKind,
    capabilities: EnvironmentCapabilities,
    state: DesktopModalState,
    active_job_id: Option<u64>,
    scroll: usize,
    last_max_scroll: Cell<usize>,
    last_page_height: Cell<usize>,
}

impl DesktopToolsModal {
    pub fn loading(
        env_id: String,
        project_id: Option<String>,
        kind: DesktopToolKind,
        capabilities: EnvironmentCapabilities,
        label: impl Into<String>,
    ) -> Self {
        Self {
            env_id,
            project_id,
            kind,
            capabilities,
            state: DesktopModalState::Loading {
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
        project_id: Option<String>,
        kind: DesktopToolKind,
        capabilities: EnvironmentCapabilities,
        operation: DesktopOperation,
        confirmation: DesktopConfirmation,
    ) -> Self {
        Self {
            env_id,
            project_id,
            kind,
            capabilities,
            state: DesktopModalState::Confirm {
                operation,
                confirmation,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn lines(
        env_id: String,
        project_id: Option<String>,
        kind: DesktopToolKind,
        capabilities: EnvironmentCapabilities,
        lines: Vec<String>,
        can_refresh: bool,
    ) -> Self {
        Self {
            env_id,
            project_id,
            kind,
            capabilities,
            state: DesktopModalState::Lines {
                lines,
                unconfirmed: false,
                can_refresh,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn error(
        env_id: String,
        project_id: Option<String>,
        kind: DesktopToolKind,
        capabilities: EnvironmentCapabilities,
        message: impl Into<String>,
    ) -> Self {
        Self {
            env_id,
            project_id,
            kind,
            capabilities,
            state: DesktopModalState::Error {
                message: message.into(),
                unconfirmed: false,
                can_refresh: false,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn kind(&self) -> DesktopToolKind {
        self.kind
    }

    pub fn active_job_id(&self) -> Option<u64> {
        self.active_job_id
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    pub fn is_confirming(&self) -> bool {
        matches!(self.state, DesktopModalState::Confirm { .. })
    }

    pub fn set_capabilities(&mut self, capabilities: EnvironmentCapabilities) {
        self.capabilities = capabilities;
    }

    pub fn set_git_tab(&mut self, tab: GitViewTab) {
        self.kind = DesktopToolKind::Git(tab);
        self.scroll = 0;
    }

    pub fn set_loading(&mut self, job_id: Option<u64>, label: impl Into<String>) {
        self.active_job_id = job_id;
        self.state = DesktopModalState::Loading {
            label: label.into(),
        };
        self.scroll = 0;
    }

    pub fn set_lines(&mut self, lines: Vec<String>, unconfirmed: bool, can_refresh: bool) {
        self.active_job_id = None;
        self.state = DesktopModalState::Lines {
            lines,
            unconfirmed,
            can_refresh,
        };
        self.scroll = 0;
    }

    pub fn set_error(&mut self, message: impl Into<String>, unconfirmed: bool, can_refresh: bool) {
        self.active_job_id = None;
        self.state = DesktopModalState::Error {
            message: message.into(),
            unconfirmed,
            can_refresh,
        };
        self.scroll = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if matches!(key.code, KeyCode::Char('c') if ctrl) {
            return ModalOutcome::Cancel;
        }
        if let DesktopModalState::Confirm { operation, .. } = &self.state {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    ModalOutcome::Submit(ModalResult::DesktopToolsAction(
                        DesktopToolsAction::CancelPending,
                    ))
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let confirmed = operation.clone().confirm();
                    self.set_loading(None, format!("Running {}...", confirmed.label()));
                    ModalOutcome::Submit(ModalResult::DesktopToolsAction(
                        DesktopToolsAction::ConfirmOperation(confirmed),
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

        if let DesktopToolKind::Git(tab) = self.kind {
            let next_tab = match key.code {
                KeyCode::Tab if !shift => Some(tab.next()),
                KeyCode::BackTab | KeyCode::Tab => Some(tab.prev()),
                KeyCode::Right | KeyCode::Char('l') => Some(tab.next()),
                KeyCode::Left | KeyCode::Char('h') => Some(tab.prev()),
                KeyCode::Char('1') => Some(GitViewTab::Branches),
                KeyCode::Char('2') => Some(GitViewTab::Status),
                KeyCode::Char('3') => Some(GitViewTab::Diff),
                _ => None,
            };
            if let Some(target) = next_tab {
                self.set_git_tab(target);
                return ModalOutcome::Submit(ModalResult::DesktopToolsAction(
                    DesktopToolsAction::SwitchGitTab(target),
                ));
            }
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ModalOutcome::Cancel,
            KeyCode::Char('r') => {
                let can_refresh = match &self.state {
                    DesktopModalState::Lines { can_refresh, .. }
                    | DesktopModalState::Error { can_refresh, .. } => *can_refresh,
                    _ => false,
                };
                if can_refresh {
                    ModalOutcome::Submit(ModalResult::DesktopToolsAction(
                        DesktopToolsAction::Refresh,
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
        let is_confirm = matches!(self.state, DesktopModalState::Confirm { .. });
        let base_title = match self.kind {
            DesktopToolKind::Git(_) => "Git (read-only)",
            DesktopToolKind::BrowserOpen => "Browser Open",
            DesktopToolKind::Settings => "Settings / Status (read-only)",
            DesktopToolKind::Theme => "Theme",
        };
        let title = if is_confirm {
            format!(" Confirm {base_title} ")
        } else {
            format!(" {base_title} ({}) ", one_line(&self.env_id))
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
            .title(Span::styled(title, title_style));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 12 {
            return;
        }

        let has_tabs = matches!(self.kind, DesktopToolKind::Git(_)) && !is_confirm;
        let has_mismatch = self.capabilities.version_mismatch;
        let [tab_area, banner_area, body_area, hint_area] = Layout::vertical([
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(u16::from(has_mismatch)),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        if has_tabs && let DesktopToolKind::Git(active) = self.kind {
            let tabs_text = GitViewTab::ALL
                .iter()
                .map(|tab| {
                    if *tab == active {
                        format!("[{}]", tab.label())
                    } else {
                        format!(" {} ", tab.label())
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            frame.render_widget(
                Paragraph::new(truncate_to_width(&tabs_text, tab_area.width as usize))
                    .style(theme.bold()),
                tab_area,
            );
        }

        if has_mismatch && let Some(banner) = self.capabilities.mismatch_banner() {
            frame.render_widget(
                Paragraph::new(truncate_to_width(&banner, banner_area.width as usize))
                    .style(theme.warning_bold()),
                banner_area,
            );
        }

        let body = self.build_body_lines(body_area.width as usize, theme);
        let view_h = body_area.height as usize;
        let max_scroll = body.len().saturating_sub(view_h);
        self.last_max_scroll.set(max_scroll);
        self.last_page_height.set(view_h.max(1));
        let visible: Vec<Line<'static>> = body
            .into_iter()
            .skip(self.scroll.min(max_scroll))
            .take(view_h)
            .collect();
        frame.render_widget(Paragraph::new(visible), body_area);

        let hint = if is_confirm {
            "y/Enter confirm once · n/Esc cancel"
        } else if matches!(self.kind, DesktopToolKind::Git(_)) {
            "Tab/←→ view · ↑↓ scroll · r refresh · Esc close"
        } else if matches!(
            &self.state,
            DesktopModalState::Lines {
                can_refresh: true,
                ..
            } | DesktopModalState::Error {
                can_refresh: true,
                ..
            }
        ) {
            "↑↓ scroll · r refresh · Esc close"
        } else {
            "↑↓ scroll · Esc close"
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
            DesktopModalState::Loading { label } => {
                lines.push(Line::styled(trunc(&one_line(label)), theme.accent()));
            }
            DesktopModalState::Lines {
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
                    lines.push(Line::styled(trunc("No output returned."), theme.dim()));
                } else {
                    for row in content {
                        for part in wrap_line(&one_line(row), width.max(10)) {
                            lines.push(Line::raw(part));
                        }
                    }
                }
            }
            DesktopModalState::Error {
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
            DesktopModalState::Confirm {
                operation,
                confirmation,
            } => {
                let wrap_w = width.max(10);
                for part in wrap_line(&format!("Environment: {}", one_line(&self.env_id)), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                for part in wrap_line(
                    &format!("Action: {}", one_line(&confirmation.action)),
                    wrap_w,
                ) {
                    lines.push(Line::raw(part));
                }
                let full_target = full_desktop_target(operation, &confirmation.target);
                for part in wrap_line(&format!("Target: {}", one_line(&full_target)), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                lines.push(Line::raw(""));
                for part in wrap_line(&one_line(&confirmation.summary), wrap_w) {
                    lines.push(Line::raw(part));
                }
                if let Some(warning) = &confirmation.warning {
                    for part in wrap_line(&one_line(warning), wrap_w) {
                        lines.push(Line::styled(part, theme.warning_bold()));
                    }
                }
                for part in wrap_line("Actions execute once and never auto-retry.", wrap_w) {
                    lines.push(Line::styled(part, theme.dim()));
                }
            }
        }
        lines
    }
}

fn full_desktop_target(operation: &DesktopOperation, fallback: &str) -> String {
    match operation {
        DesktopOperation::BrowserOpen { url, .. } => url.clone(),
        DesktopOperation::ThemeSet { target, .. } => match target {
            ThemeTarget::Id { id } => id.clone(),
            ThemeTarget::File { path, id: Some(id) } => format!("{path} ({id})"),
            ThemeTarget::File { path, id: None } => path.clone(),
        },
        DesktopOperation::ThemeClear { .. } => "local environment theme".into(),
        _ => fallback.to_owned(),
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
