//! Scrollable `/projects` modal for list, rename, and remove with explicit confirmations (L3, ADR-0016).

use super::{ModalOutcome, ModalResult};
use crate::env::capabilities::EnvironmentCapabilities;
use crate::env::local_cli::projects::{
    ProjectConfirmationSummary, ProjectIdentity, ProjectOperation, ProjectRemoveRequest,
};
use crate::one_line;
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use std::cell::Cell;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectOpsAction {
    OpenProject { env_id: String, project_id: String },
    RefreshList,
    ConfirmMutation(ProjectOperation),
    CancelPending,
}

enum ProjectOpsState {
    List {
        projects: Vec<ProjectIdentity>,
        selected: usize,
    },
    ConfirmRename {
        operation: ProjectOperation,
        summary: ProjectConfirmationSummary,
    },
    ConfirmRemove {
        target: ProjectIdentity,
        force: bool,
        force_requested: bool,
    },
    Loading {
        label: String,
    },
    Result {
        title: String,
        lines: Vec<String>,
        unconfirmed: bool,
    },
    Error {
        message: String,
        unconfirmed: bool,
    },
}

pub struct ProjectOpsModal {
    pub env_id: String,
    capabilities: EnvironmentCapabilities,
    state: ProjectOpsState,
    active_job_id: Option<u64>,
    scroll: usize,
    last_max_scroll: Cell<usize>,
    last_page_height: Cell<usize>,
}

impl ProjectOpsModal {
    pub fn list(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        projects: Vec<ProjectIdentity>,
    ) -> Self {
        Self {
            env_id,
            capabilities,
            state: ProjectOpsState::List {
                projects,
                selected: 0,
            },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn confirm_rename(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        operation: ProjectOperation,
    ) -> Self {
        let summary = operation.confirmation_summary();
        Self {
            env_id,
            capabilities,
            state: ProjectOpsState::ConfirmRename { operation, summary },
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    /// Creates a remove confirmation modal. `--force` ALWAYS starts unchecked (`false`)
    /// so deleting a project and all its threads requires an explicit toggle + confirm.
    pub fn confirm_remove(
        env_id: String,
        capabilities: EnvironmentCapabilities,
        target: ProjectIdentity,
        force_requested: bool,
    ) -> Self {
        Self {
            env_id,
            capabilities,
            state: ProjectOpsState::ConfirmRemove {
                target,
                force: false,
                force_requested,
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
            state: ProjectOpsState::Error {
                message: message.into(),
                unconfirmed: false,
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
        matches!(
            self.state,
            ProjectOpsState::ConfirmRename { .. } | ProjectOpsState::ConfirmRemove { .. }
        )
    }

    pub fn remove_force_checked(&self) -> Option<bool> {
        match &self.state {
            ProjectOpsState::ConfirmRemove { force, .. } => Some(*force),
            _ => None,
        }
    }

    pub fn set_capabilities(&mut self, capabilities: EnvironmentCapabilities) {
        self.capabilities = capabilities;
    }

    pub fn set_list(&mut self, projects: Vec<ProjectIdentity>) {
        self.active_job_id = None;
        self.state = ProjectOpsState::List {
            projects,
            selected: 0,
        };
        self.scroll = 0;
    }

    pub fn set_loading(&mut self, job_id: Option<u64>, label: impl Into<String>) {
        self.active_job_id = job_id;
        self.state = ProjectOpsState::Loading {
            label: label.into(),
        };
        self.scroll = 0;
    }

    pub fn set_result(&mut self, title: impl Into<String>, lines: Vec<String>, unconfirmed: bool) {
        self.active_job_id = None;
        self.state = ProjectOpsState::Result {
            title: title.into(),
            lines,
            unconfirmed,
        };
        self.scroll = 0;
    }

    pub fn set_error(&mut self, message: impl Into<String>, unconfirmed: bool) {
        self.active_job_id = None;
        self.state = ProjectOpsState::Error {
            message: message.into(),
            unconfirmed,
        };
        self.scroll = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Char('c') if ctrl) {
            return ModalOutcome::Cancel;
        }
        match &mut self.state {
            ProjectOpsState::ConfirmRename { operation, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                        ProjectOpsAction::CancelPending,
                    ))
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let confirmed = confirm_project_op(operation.clone());
                    self.set_loading(None, format!("Submitting {}...", confirmed.label()));
                    ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                        ProjectOpsAction::ConfirmMutation(confirmed),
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
            },
            ProjectOpsState::ConfirmRemove { target, force, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                        ProjectOpsAction::CancelPending,
                    ))
                }
                KeyCode::Char(' ') | KeyCode::Char('f') | KeyCode::Char('F') => {
                    *force = !*force;
                    ModalOutcome::Continue
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let op = ProjectOperation::Remove(
                        ProjectRemoveRequest::new(target.clone())
                            .with_force(*force)
                            .with_confirmed(true),
                    );
                    self.set_loading(None, format!("Submitting {}...", op.label()));
                    ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                        ProjectOpsAction::ConfirmMutation(op),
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
            },
            ProjectOpsState::List { projects, selected } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => ModalOutcome::Cancel,
                KeyCode::Char('r') => ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                    ProjectOpsAction::RefreshList,
                )),
                KeyCode::Down | KeyCode::Char('j') => {
                    if !projects.is_empty() {
                        *selected = (*selected + 1) % projects.len();
                    }
                    ModalOutcome::Continue
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if !projects.is_empty() {
                        *selected = if *selected == 0 {
                            projects.len() - 1
                        } else {
                            *selected - 1
                        };
                    }
                    ModalOutcome::Continue
                }
                KeyCode::Enter => {
                    if let Some(proj) = projects.get(*selected) {
                        ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                            ProjectOpsAction::OpenProject {
                                env_id: proj.env_id.clone(),
                                project_id: proj.project_id.clone(),
                            },
                        ))
                    } else {
                        ModalOutcome::Cancel
                    }
                }
                _ => ModalOutcome::Continue,
            },
            ProjectOpsState::Loading { .. }
            | ProjectOpsState::Result { .. }
            | ProjectOpsState::Error { .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => ModalOutcome::Cancel,
                KeyCode::Char('r') => ModalOutcome::Submit(ModalResult::ProjectOpsAction(
                    ProjectOpsAction::RefreshList,
                )),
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
            },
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
        let is_confirm = self.is_confirming();
        let title = match &self.state {
            ProjectOpsState::List { .. } => format!(" Projects ({}) ", one_line(&self.env_id)),
            ProjectOpsState::ConfirmRename { .. } => " Confirm Project Rename ".into(),
            ProjectOpsState::ConfirmRemove { .. } => " Confirm Project Remove ".into(),
            ProjectOpsState::Loading { .. } => format!(" Projects ({}) ", one_line(&self.env_id)),
            ProjectOpsState::Result { title, .. } => format!(" Projects: {} ", one_line(title)),
            ProjectOpsState::Error { .. } => format!(" Projects ({}) ", one_line(&self.env_id)),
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
            ProjectOpsState::List { .. } => "↑↓ select · Enter open · r refresh · Esc close",
            ProjectOpsState::ConfirmRename { .. } => "y/Enter rename once · n/Esc cancel",
            ProjectOpsState::ConfirmRemove { .. } => {
                "Space/f toggle --force · y/Enter remove once · n/Esc cancel"
            }
            _ => "↑↓ scroll · r refresh list · Esc close",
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
            ProjectOpsState::List { projects, selected } => {
                if projects.is_empty() {
                    lines.push(Line::styled(
                        trunc("No registered projects in this Environment."),
                        theme.dim(),
                    ));
                } else {
                    for (idx, proj) in projects.iter().enumerate() {
                        let marker = if idx == *selected { "› " } else { "  " };
                        let style = if idx == *selected {
                            theme.selected()
                        } else {
                            theme.bold()
                        };
                        let archived = if proj.archived { " [archived]" } else { "" };
                        let line = format!(
                            "{marker}{} ({}){archived}",
                            one_line(&proj.title),
                            one_line(&proj.project_id)
                        );
                        lines.push(Line::styled(trunc(&line), style));
                        let root = format!("    {}", one_line(&proj.workspace_root));
                        lines.push(Line::styled(trunc(&root), theme.dim()));
                    }
                }
            }
            ProjectOpsState::ConfirmRename { summary, .. } => {
                let wrap_w = width.max(10);
                for part in wrap_line(&format!("Env: {}", one_line(&summary.env_id)), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                for part in wrap_line(&format!("ID:  {}", one_line(&summary.project_id)), wrap_w) {
                    lines.push(Line::raw(part));
                }
                for part in wrap_line(
                    &format!("Root: {}", one_line(&summary.workspace_root)),
                    wrap_w,
                ) {
                    lines.push(Line::raw(part));
                }
                lines.push(Line::raw(""));
                for part in wrap_line(&one_line(&summary.action), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                for part in wrap_line(&one_line(&summary.warning), wrap_w) {
                    lines.push(Line::styled(part, theme.warning()));
                }
                for part in wrap_line("Executes once and never auto-retries.", wrap_w) {
                    lines.push(Line::styled(part, theme.dim()));
                }
            }
            ProjectOpsState::ConfirmRemove {
                target,
                force,
                force_requested,
            } => {
                let wrap_w = width.max(10);
                let op = ProjectOperation::Remove(
                    ProjectRemoveRequest::new(target.clone()).with_force(*force),
                );
                let summary = op.confirmation_summary();
                for part in wrap_line(&format!("Env: {}", one_line(&summary.env_id)), wrap_w) {
                    lines.push(Line::styled(part, theme.bold()));
                }
                for part in wrap_line(&format!("Title: {}", one_line(&summary.title)), wrap_w) {
                    lines.push(Line::raw(part));
                }
                for part in wrap_line(&format!("ID:    {}", one_line(&summary.project_id)), wrap_w)
                {
                    lines.push(Line::raw(part));
                }
                for part in wrap_line(
                    &format!("Root:  {}", one_line(&summary.workspace_root)),
                    wrap_w,
                ) {
                    lines.push(Line::raw(part));
                }
                lines.push(Line::raw(""));
                let box_mark = if *force { "[x]" } else { "[ ]" };
                let force_line = if *force_requested && !*force {
                    format!("{box_mark} --force (requested; press Space/f to enable)")
                } else {
                    format!("{box_mark} --force (delete project AND ALL its threads)")
                };
                let force_style = if *force {
                    theme.warning_bold()
                } else {
                    theme.bold()
                };
                for part in wrap_line(&force_line, wrap_w) {
                    lines.push(Line::styled(part, force_style));
                }
                for part in wrap_line(&one_line(&summary.warning), wrap_w) {
                    lines.push(Line::styled(
                        part,
                        if *force {
                            theme.warning_bold()
                        } else {
                            theme.warning()
                        },
                    ));
                }
                for part in wrap_line("Executes once and never auto-retries.", wrap_w) {
                    lines.push(Line::styled(part, theme.dim()));
                }
            }
            ProjectOpsState::Loading { label } => {
                lines.push(Line::styled(trunc(&one_line(label)), theme.accent()));
            }
            ProjectOpsState::Result {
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
                for row in content {
                    for part in wrap_line(&one_line(row), width.max(10)) {
                        lines.push(Line::raw(part));
                    }
                }
            }
            ProjectOpsState::Error {
                message,
                unconfirmed,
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
        }
        lines
    }
}

fn confirm_project_op(op: ProjectOperation) -> ProjectOperation {
    match op {
        ProjectOperation::Rename(req) => ProjectOperation::Rename(req.with_confirmed(true)),
        ProjectOperation::Remove(req) => ProjectOperation::Remove(req.with_confirmed(true)),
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
