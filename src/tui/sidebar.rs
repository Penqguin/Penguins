//! Docked Herdr-style Sidebar pane (ADR-0004, ADR-0008).
//!
//! # Interaction Contract
//! - Displays Environments (header hidden when only one is configured), Projects, Threads
//!   with collapsible nested subagent trees, and active Workflows (auto-hidden when empty).
//! - Renders 5-state Attention badges (`Blocked` > `Failed` > `Working` > `Done` > `Idle`),
//!   muted `(def)` indicator for deferred requests, `+N` queue counts, and bubbled `▲`
//!   attention badges on collapsed parent threads.
//! - Keys: `j`/`k` highlight without switching panes; `Space` peeks in-place keeping
//!   Sidebar focus; `Enter` opens and focuses Composer; `v`/`s` side-by-side split;
//!   `w` promotes to dedicated Thread window; `n` new thread; `b` jumps to next blocked
//!   (auto-expanding `expand_ancestors`); `t` opens Companion shell; `/` live fuzzy filter;
//!   `r` rename; `x` checks active shell jobs then opens archive/delete confirmation.

use crate::config::Config;
use crate::one_line;
use crate::protocol::{
    AttentionState, HubClient, HubEvent, HubRequest, HubResponse, SidebarAction,
    SidebarProjectNode, SidebarSnapshot, SidebarThreadNode, ThreadAttention, ThreadMeta,
    WorkflowSummary,
};
use crate::theme::{Theme, spinner_frame, truncate_to_width};
use crate::tui::TerminalSession;
use crate::tui::modals::{ArchiveDeleteModal, Modal, ModalOutcome, ModalResult, RenameThreadModal};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarRow {
    Environment {
        env_id: String,
        label: String,
        connected: bool,
        is_remote: bool,
    },
    Project {
        env_id: String,
        project_id: String,
        title: String,
        collapsed: bool,
    },
    Thread {
        env_id: String,
        project_id: String,
        meta: Box<ThreadMeta>,
        attention: ThreadAttention,
        depth: usize,
        has_children: bool,
        expanded: bool,
        is_focused: bool,
        has_window: bool,
    },
    WorkflowsHeader,
    Workflow(WorkflowSummary),
}

impl SidebarRow {
    pub fn thread_id(&self) -> Option<&str> {
        match self {
            Self::Thread { meta, .. } => Some(&meta.thread_id),
            _ => None,
        }
    }

    pub fn env_id(&self) -> Option<&str> {
        match self {
            Self::Environment { env_id, .. }
            | Self::Project { env_id, .. }
            | Self::Thread { env_id, .. } => Some(env_id),
            Self::Workflow(w) => Some(&w.env_id),
            Self::WorkflowsHeader => None,
        }
    }

    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project { project_id, .. } | Self::Thread { project_id, .. } => Some(project_id),
            _ => None,
        }
    }
}

pub struct Sidebar {
    pub snapshot: SidebarSnapshot,
    pub rows: Vec<SidebarRow>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub collapsed_projects: BTreeSet<String>,
    pub expanded_threads: BTreeSet<String>,
    pub filter_active: bool,
    pub filter_query: String,
    pub modal: Option<Modal>,
    pub mouse_enabled: bool,
    pub theme: Theme,
    pub should_quit: bool,

    status_toast: Option<(String, Instant)>,
    last_click: Option<(usize, Instant)>,
    last_area: Rect,
    list_area: Rect,
    started_at: Instant,
}

impl Sidebar {
    pub fn new(config: &Config) -> Self {
        Self {
            snapshot: SidebarSnapshot::default(),
            rows: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            collapsed_projects: BTreeSet::new(),
            expanded_threads: BTreeSet::new(),
            filter_active: false,
            filter_query: String::new(),
            modal: None,
            mouse_enabled: config.mouse,
            theme: Theme::detect(),
            should_quit: false,
            status_toast: None,
            last_click: None,
            last_area: Rect::default(),
            list_area: Rect::default(),
            started_at: Instant::now(),
        }
    }

    pub fn toast(&self) -> Option<&str> {
        self.status_toast
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(m, _)| m.as_str())
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + Duration::from_secs(2)));
    }

    pub fn sync_initial(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        match client.request(HubRequest::SubscribeSidebar)? {
            HubResponse::Sidebar(snapshot) => self.apply_snapshot(snapshot),
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
        Ok(())
    }

    pub fn apply_snapshot(&mut self, snapshot: SidebarSnapshot) {
        let prev_selected_id = self
            .rows
            .get(self.selected)
            .and_then(SidebarRow::thread_id)
            .map(str::to_owned);
        self.snapshot = snapshot;
        self.rebuild_rows();
        if let Some(tid) = prev_selected_id
            && let Some(pos) = self.rows.iter().position(|r| r.thread_id() == Some(&tid))
        {
            self.selected = pos;
        } else if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    pub fn apply_hub_event(&mut self, event: HubEvent) {
        match event {
            HubEvent::SidebarUpdated(snapshot) => self.apply_snapshot(snapshot),
            HubEvent::Notice(msg) | HubEvent::Error(msg) => self.set_toast(msg),
            HubEvent::Shutdown => self.should_quit = true,
            _ => {}
        }
    }

    pub fn expand_ancestors(&mut self, ancestors: &[String]) {
        for ancestor_id in ancestors {
            self.expanded_threads.insert(ancestor_id.clone());
        }
        self.rebuild_rows();
    }

    pub fn select_thread(&mut self, thread_id: &str) {
        // Ensure parent project is expanded if needed.
        if let Some(proj_id) = find_project_for_thread(&self.snapshot.projects, thread_id) {
            self.collapsed_projects.remove(&proj_id);
        }
        self.rebuild_rows();
        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| r.thread_id() == Some(thread_id))
        {
            self.selected = pos;
        }
    }

    pub fn selected_row(&self) -> Option<&SidebarRow> {
        self.rows.get(self.selected)
    }

    pub fn row_screen_y(&self, row_idx: usize) -> Option<u16> {
        if row_idx < self.scroll_offset || row_idx >= self.rows.len() {
            return None;
        }
        let rel = (row_idx - self.scroll_offset) as u16;
        (rel < self.list_area.height).then_some(self.list_area.y + rel)
    }

    pub fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        let multi_env = self.snapshot.environments.len() > 1;
        let query = self.filter_query.trim().to_ascii_lowercase();
        let filtering = !query.is_empty();

        if multi_env {
            for env in &self.snapshot.environments {
                let env_projects: Vec<&SidebarProjectNode> = self
                    .snapshot
                    .projects
                    .iter()
                    .filter(|p| p.env_id == env.id)
                    .collect();
                let env_has_match = !filtering
                    || fuzzy_matches(&env.label, &query)
                    || env_projects.iter().any(|p| project_matches(p, &query));
                if !env_has_match {
                    continue;
                }
                rows.push(SidebarRow::Environment {
                    env_id: env.id.clone(),
                    label: env.label.clone(),
                    connected: env.connected,
                    is_remote: matches!(env.kind, crate::protocol::EnvironmentKind::Remote),
                });
                for proj in env_projects {
                    self.push_project_rows(proj, &query, filtering, &mut rows);
                }
            }
        } else {
            for proj in &self.snapshot.projects {
                self.push_project_rows(proj, &query, filtering, &mut rows);
            }
        }

        if !self.snapshot.workflows.is_empty() {
            let matching_workflows: Vec<&WorkflowSummary> = self
                .snapshot
                .workflows
                .iter()
                .filter(|w| !filtering || fuzzy_matches(&w.title, &query))
                .collect();
            if !matching_workflows.is_empty() {
                rows.push(SidebarRow::WorkflowsHeader);
                for wf in matching_workflows {
                    rows.push(SidebarRow::Workflow(wf.clone()));
                }
            }
        }

        self.rows = rows;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn push_project_rows(
        &self,
        proj: &SidebarProjectNode,
        query: &str,
        filtering: bool,
        rows: &mut Vec<SidebarRow>,
    ) {
        if filtering && !project_matches(proj, query) {
            return;
        }
        let collapsed = !filtering && self.collapsed_projects.contains(&proj.id);
        rows.push(SidebarRow::Project {
            env_id: proj.env_id.clone(),
            project_id: proj.id.clone(),
            title: proj.title.clone(),
            collapsed,
        });
        if !collapsed {
            for thread in &proj.threads {
                self.push_thread_rows(thread, 0, query, filtering, rows);
            }
        }
    }

    fn push_thread_rows(
        &self,
        node: &SidebarThreadNode,
        depth: usize,
        query: &str,
        filtering: bool,
        rows: &mut Vec<SidebarRow>,
    ) {
        if filtering && !thread_tree_matches(node, query) {
            return;
        }
        let has_children = !node.children.is_empty();
        let expanded = filtering || self.expanded_threads.contains(&node.meta.thread_id);
        let is_focused = self
            .snapshot
            .focused_thread_id
            .as_deref()
            .is_some_and(|id| id == node.meta.thread_id);
        let has_window = self
            .snapshot
            .open_window_thread_ids
            .iter()
            .any(|id| id == &node.meta.thread_id);
        rows.push(SidebarRow::Thread {
            env_id: node.meta.env_id.clone(),
            project_id: node.meta.project_id.clone(),
            meta: Box::new(node.meta.clone()),
            attention: node.attention.clone(),
            depth,
            has_children,
            expanded,
            is_focused,
            has_window,
        });
        if has_children && expanded {
            for child in &node.children {
                self.push_thread_rows(child, depth + 1, query, filtering, rows);
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> Result<(), String> {
        if let Some(modal) = &mut self.modal {
            match modal.handle_key(key) {
                ModalOutcome::Continue => return Ok(()),
                ModalOutcome::Cancel => {
                    self.modal = None;
                    return Ok(());
                }
                ModalOutcome::Submit(result) => {
                    self.modal = None;
                    return self.apply_modal_result(result, client);
                }
            }
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.filter_active {
            return self.handle_filter_key(key);
        }

        match key.code {
            KeyCode::Char('q') if !ctrl => {
                self.should_quit = true;
            }
            KeyCode::Char('c' | 'd') if ctrl => {
                self.should_quit = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(-1);
            }
            KeyCode::Char('/') => {
                self.filter_active = true;
            }
            KeyCode::Esc if !self.filter_query.is_empty() => {
                self.filter_query.clear();
                self.rebuild_rows();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.collapse_selected();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.expand_selected();
            }
            KeyCode::Char(' ') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::Peek {
                            env_id,
                            thread_id: meta.thread_id,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Enter => match self.selected_row().cloned() {
                Some(SidebarRow::Thread { env_id, meta, .. }) => {
                    self.dispatch_action(
                        SidebarAction::Open {
                            env_id,
                            thread_id: meta.thread_id,
                        },
                        client,
                    )?;
                }
                Some(SidebarRow::Project { project_id, .. }) => {
                    self.toggle_project_collapse(&project_id);
                }
                _ => {}
            },
            KeyCode::Char('v') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::Split {
                            env_id,
                            thread_id: meta.thread_id,
                            vertical: true,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('s') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::Split {
                            env_id,
                            thread_id: meta.thread_id,
                            vertical: false,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('w') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::OpenWindow {
                            env_id,
                            thread_id: meta.thread_id,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('n') => {
                if let Some((env_id, project_id)) = self.selected_env_and_project() {
                    self.dispatch_action(SidebarAction::NewThread { env_id, project_id }, client)?;
                }
            }
            KeyCode::Char('b') => {
                let current_thread_id = self
                    .selected_row()
                    .and_then(SidebarRow::thread_id)
                    .map(str::to_owned);
                self.dispatch_action(SidebarAction::NextBlocked { current_thread_id }, client)?;
            }
            KeyCode::Char('t') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::OpenShell {
                            env_id,
                            thread_id: meta.thread_id,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('r') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.modal = Some(Modal::RenameThread(RenameThreadModal::new(
                        env_id,
                        meta.thread_id,
                        &meta.title,
                    )));
                }
            }
            KeyCode::Char('x') => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    match client.request(HubRequest::CheckShellJobs {
                        env_id: env_id.clone(),
                        thread_id: meta.thread_id.clone(),
                    }) {
                        Ok(HubResponse::ShellJobs(jobs)) => {
                            self.modal = Some(Modal::ArchiveDelete(ArchiveDeleteModal::new(
                                env_id,
                                meta.thread_id,
                                meta.title,
                                jobs,
                            )));
                        }
                        Ok(HubResponse::Error(err)) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                        Ok(_) => {
                            self.set_toast("Unexpected Hub response while inspecting shell jobs.");
                        }
                        Err(err) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> Result<(), String> {
        match key.code {
            KeyCode::Esc => {
                self.filter_active = false;
                self.filter_query.clear();
                self.rebuild_rows();
            }
            KeyCode::Enter => {
                self.filter_active = false;
            }
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Backspace => {
                self.filter_query.pop();
                self.rebuild_rows();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.filter_query.push(c);
                self.rebuild_rows();
            }
            _ => {}
        }
        Ok(())
    }

    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        if !self.mouse_enabled {
            return Ok(());
        }
        if let Some(modal) = &mut self.modal {
            let area = if self.last_area.width > 0 && self.last_area.height > 0 {
                self.last_area
            } else {
                Rect::new(0, 0, 80, 30)
            };
            match modal.handle_mouse(mouse, area) {
                ModalOutcome::Cancel => self.modal = None,
                ModalOutcome::Submit(res) => {
                    self.modal = None;
                    self.apply_modal_result(res, client)?;
                }
                ModalOutcome::Continue => {}
            }
            return Ok(());
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => self.move_selection(-1),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                if !rect_contains(self.list_area, mouse.column, mouse.row) {
                    return Ok(());
                }
                let rel_row = (mouse.row - self.list_area.y) as usize;
                let idx = self.scroll_offset + rel_row;
                if idx >= self.rows.len() {
                    return Ok(());
                }
                self.selected = idx;

                let is_double = self.last_click.is_some_and(|(prev_idx, at)| {
                    prev_idx == idx && at.elapsed() <= DOUBLE_CLICK_WINDOW
                });
                self.last_click = Some((idx, Instant::now()));

                match self.rows[idx].clone() {
                    SidebarRow::Project { project_id, .. } => {
                        self.toggle_project_collapse(&project_id);
                    }
                    SidebarRow::Thread {
                        env_id,
                        meta,
                        depth,
                        has_children,
                        ..
                    } => {
                        let chevron_x = self.list_area.x + (depth * 2) as u16;
                        if has_children && mouse.column <= chevron_x.saturating_add(2) {
                            self.toggle_thread_expand(&meta.thread_id);
                        } else if is_double {
                            self.dispatch_action(
                                SidebarAction::Open {
                                    env_id,
                                    thread_id: meta.thread_id,
                                },
                                client,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch_action(
        &mut self,
        action: SidebarAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match client.request(HubRequest::SidebarAction(action))? {
            HubResponse::NextBlockedResult {
                thread_id,
                expand_ancestors,
                ..
            } => {
                self.expand_ancestors(&expand_ancestors);
                self.select_thread(&thread_id);
            }
            HubResponse::NoBlockedThreads => {
                self.set_toast("No blocked threads");
            }
            HubResponse::Error(err) => {
                self.set_toast(err);
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_modal_result(
        &mut self,
        result: ModalResult,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match result {
            ModalResult::Rename {
                env_id,
                thread_id,
                title,
            } => {
                self.dispatch_action(
                    SidebarAction::RenameThread {
                        env_id,
                        thread_id,
                        title,
                    },
                    client,
                )?;
            }
            ModalResult::ArchiveDelete {
                env_id,
                thread_id,
                delete,
                remove_clean_worktree,
            } => {
                let action = if delete {
                    SidebarAction::DeleteThread {
                        env_id,
                        thread_id,
                        remove_clean_worktree,
                    }
                } else {
                    SidebarAction::ArchiveThread {
                        env_id,
                        thread_id,
                        remove_clean_worktree,
                    }
                };
                self.dispatch_action(action, client)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.rows.len() as isize;
        let next = (self.selected as isize + delta).clamp(0, len - 1) as usize;
        self.selected = next;
    }

    fn toggle_project_collapse(&mut self, project_id: &str) {
        if !self.collapsed_projects.remove(project_id) {
            self.collapsed_projects.insert(project_id.to_owned());
        }
        self.rebuild_rows();
    }

    fn toggle_thread_expand(&mut self, thread_id: &str) {
        if !self.expanded_threads.remove(thread_id) {
            self.expanded_threads.insert(thread_id.to_owned());
        }
        self.rebuild_rows();
    }

    fn collapse_selected(&mut self) {
        match self.selected_row().cloned() {
            Some(SidebarRow::Project {
                project_id,
                collapsed,
                ..
            }) if !collapsed => {
                self.collapsed_projects.insert(project_id);
                self.rebuild_rows();
            }
            Some(SidebarRow::Thread {
                meta,
                has_children,
                expanded,
                project_id,
                ..
            }) => {
                if has_children && expanded {
                    self.expanded_threads.remove(&meta.thread_id);
                    self.rebuild_rows();
                } else if let Some(parent_id) = meta.parent_thread_id {
                    self.expanded_threads.remove(&parent_id);
                    self.rebuild_rows();
                    self.select_thread(&parent_id);
                } else {
                    self.collapsed_projects.insert(project_id.clone());
                    self.rebuild_rows();
                    if let Some(pos) = self.rows.iter().position(|r| {
                        matches!(r, SidebarRow::Project { project_id: pid, .. } if pid == &project_id)
                    }) {
                        self.selected = pos;
                    }
                }
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self) {
        match self.selected_row().cloned() {
            Some(SidebarRow::Project {
                project_id,
                collapsed,
                ..
            }) if collapsed => {
                self.collapsed_projects.remove(&project_id);
                self.rebuild_rows();
            }
            Some(SidebarRow::Thread {
                meta,
                has_children,
                expanded,
                ..
            }) if has_children && !expanded => {
                self.expanded_threads.insert(meta.thread_id);
                self.rebuild_rows();
            }
            _ => {}
        }
    }

    fn selected_env_and_project(&self) -> Option<(String, String)> {
        if let Some(row) = self.selected_row() {
            if let (Some(env_id), Some(proj_id)) = (row.env_id(), row.project_id()) {
                return Some((env_id.to_owned(), proj_id.to_owned()));
            }
            if let Some(env_id) = row.env_id()
                && let Some(proj) = self.snapshot.projects.iter().find(|p| p.env_id == env_id)
            {
                return Some((proj.env_id.clone(), proj.id.clone()));
            }
        }
        self.snapshot
            .projects
            .first()
            .map(|p| (p.env_id.clone(), p.id.clone()))
    }

    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        self.last_area = area;
        let block = Block::default()
            .borders(Borders::RIGHT)
            .border_style(self.theme.border())
            .title(Span::styled(" Penguins ", self.theme.bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 2 || inner.width < 6 {
            return;
        }

        let filter_h = u16::from(self.filter_active || !self.filter_query.is_empty());
        let toast_h = u16::from(self.toast().is_some());
        let hint_h = 1u16;
        let [filter_area, list_area, toast_area, hint_area] = Layout::vertical([
            Constraint::Length(filter_h),
            Constraint::Min(1),
            Constraint::Length(toast_h),
            Constraint::Length(hint_h),
        ])
        .areas(inner);

        self.list_area = list_area;

        if filter_h > 0 {
            let prefix = if self.filter_active { "/ " } else { "Filter: " };
            let style = if self.filter_active {
                self.theme.accent_bold()
            } else {
                self.theme.dim()
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(prefix, style),
                    Span::raw(&self.filter_query),
                ])),
                filter_area,
            );
        }

        let view_h = list_area.height as usize;
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if view_h > 0 && self.selected >= self.scroll_offset + view_h {
            self.scroll_offset = self.selected + 1 - view_h;
        }

        let w = list_area.width as usize;
        let elapsed_ms = self.started_at.elapsed().as_millis();
        let lines: Vec<Line<'static>> = if self.rows.is_empty() {
            vec![Line::styled("  No projects or threads", self.theme.dim())]
        } else {
            self.rows
                .iter()
                .enumerate()
                .skip(self.scroll_offset)
                .take(view_h)
                .map(|(idx, row)| self.render_row(row, idx == self.selected, w, elapsed_ms))
                .collect()
        };
        frame.render_widget(Paragraph::new(lines), list_area);

        if toast_h > 0
            && let Some(msg) = self.toast()
        {
            frame.render_widget(
                Paragraph::new(truncate_to_width(msg, w)).style(self.theme.warning()),
                toast_area,
            );
        }

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "Spc peek · Ent open · b next! · n new · / filter",
                w,
            ))
            .style(self.theme.dim()),
            hint_area,
        );

        if let Some(modal) = &self.modal {
            modal.render(area, frame, self.theme);
        }
    }

    fn render_row(
        &self,
        row: &SidebarRow,
        selected: bool,
        width: usize,
        elapsed_ms: u128,
    ) -> Line<'static> {
        let base_style = if selected {
            self.theme.selected()
        } else {
            Style::default()
        };
        match row {
            SidebarRow::Environment {
                label,
                connected,
                is_remote,
                ..
            } => {
                let dot = if *connected { "●" } else { "○" };
                let remote = if *is_remote { " [ssh]" } else { "" };
                let text = format!("{dot} {}{remote}", one_line(label));
                let style = if selected {
                    base_style
                } else if *connected {
                    self.theme.accent_bold()
                } else {
                    self.theme.error()
                };
                Line::styled(truncate_to_width(&text, width), style)
            }
            SidebarRow::Project {
                title, collapsed, ..
            } => {
                let chevron = if *collapsed { "▸" } else { "▾" };
                let text = format!("{chevron} {}", one_line(title));
                let style = if selected {
                    base_style
                } else {
                    self.theme.bold()
                };
                Line::styled(truncate_to_width(&text, width), style)
            }
            SidebarRow::Thread {
                meta,
                attention,
                depth,
                has_children,
                expanded,
                is_focused,
                has_window,
                ..
            } => {
                let indent = "  ".repeat(*depth + 1);
                let tree_glyph = if *has_children {
                    if *expanded { "▾ " } else { "▸ " }
                } else if *is_focused {
                    "● "
                } else {
                    "  "
                };

                let (badge_str, badge_style) = match attention.state {
                    AttentionState::Blocked => ("!", self.theme.warning_bold()),
                    AttentionState::Failed => ("✖", self.theme.error()),
                    AttentionState::Working => (spinner_frame(elapsed_ms), self.theme.accent()),
                    AttentionState::DoneUnread => ("●", self.theme.success()),
                    AttentionState::Idle => ("·", self.theme.dim()),
                };

                let mut suffixes = String::new();
                if attention.bubbled_blocked && !*expanded {
                    suffixes.push_str(" ▲");
                }
                if attention.has_deferred {
                    suffixes.push_str(" (def)");
                }
                if attention.queued_count > 0 {
                    suffixes.push_str(&format!(" +{}", attention.queued_count));
                }
                if *has_window {
                    suffixes.push_str(" ⧉");
                }

                let title = one_line(&meta.title);
                if selected {
                    let full = format!("{indent}{tree_glyph}{badge_str} {title}{suffixes}");
                    Line::styled(truncate_to_width(&full, width), base_style)
                } else {
                    let prefix_w = indent.len() + tree_glyph.chars().count() + 2;
                    let max_title = width.saturating_sub(prefix_w + suffixes.chars().count());
                    let short_title = truncate_to_width(&title, max_title.max(4));
                    let mut spans = vec![
                        Span::raw(format!("{indent}{tree_glyph}")),
                        Span::styled(format!("{badge_str} "), badge_style),
                        Span::styled(
                            short_title,
                            if *is_focused {
                                self.theme.bold()
                            } else {
                                Style::default()
                            },
                        ),
                    ];
                    if attention.bubbled_blocked && !*expanded {
                        spans.push(Span::styled(" ▲", self.theme.warning_bold()));
                    }
                    if attention.has_deferred {
                        spans.push(Span::styled(" (def)", self.theme.dim()));
                    }
                    if attention.queued_count > 0 {
                        spans.push(Span::styled(
                            format!(" +{}", attention.queued_count),
                            self.theme.accent(),
                        ));
                    }
                    if *has_window {
                        spans.push(Span::styled(" ⧉", self.theme.dim()));
                    }
                    Line::from(spans)
                }
            }
            SidebarRow::WorkflowsHeader => {
                let style = if selected {
                    base_style
                } else {
                    self.theme.dim()
                };
                Line::styled(truncate_to_width("▾ Workflows", width), style)
            }
            SidebarRow::Workflow(wf) => {
                let badge = match wf.attention {
                    AttentionState::Blocked => "!",
                    AttentionState::Failed => "✖",
                    AttentionState::Working => spinner_frame(elapsed_ms),
                    AttentionState::DoneUnread => "●",
                    AttentionState::Idle => "·",
                };
                let text = format!("  {badge} {} · {}", one_line(&wf.title), wf.status);
                let style = if selected {
                    base_style
                } else if wf.attention == AttentionState::Blocked {
                    self.theme.warning_bold()
                } else {
                    Style::default()
                };
                Line::styled(truncate_to_width(&text, width), style)
            }
        }
    }
}

fn fuzzy_matches(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let lower = haystack.to_ascii_lowercase();
    if lower.contains(needle) {
        return true;
    }
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in lower.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

fn project_matches(proj: &SidebarProjectNode, query: &str) -> bool {
    fuzzy_matches(&proj.title, query) || proj.threads.iter().any(|t| thread_tree_matches(t, query))
}

fn thread_tree_matches(node: &SidebarThreadNode, query: &str) -> bool {
    fuzzy_matches(&node.meta.title, query)
        || node
            .meta
            .branch
            .as_deref()
            .is_some_and(|b| fuzzy_matches(b, query))
        || node
            .children
            .iter()
            .any(|child| thread_tree_matches(child, query))
}

fn find_project_for_thread(projects: &[SidebarProjectNode], thread_id: &str) -> Option<String> {
    fn contains_thread(nodes: &[SidebarThreadNode], tid: &str) -> bool {
        nodes
            .iter()
            .any(|n| n.meta.thread_id == tid || contains_thread(&n.children, tid))
    }
    projects
        .iter()
        .find(|p| contains_thread(&p.threads, thread_id))
        .map(|p| p.id.clone())
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Runs the alt-screen docked Sidebar event loop against the Hub.
pub fn run_sidebar_loop(mut client: Box<dyn HubClient>, config: Config) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut sidebar = Sidebar::new(&config);
    if let Err(err) = sidebar.sync_initial(client.as_mut()) {
        sidebar.set_toast(err);
    }

    loop {
        if sidebar.should_quit {
            return Ok(());
        }
        session
            .terminal
            .draw(|frame| sidebar.render(frame, frame.area()))
            .map_err(|e| format!("draw sidebar: {e}"))?;

        loop {
            match client.poll_event(Duration::from_millis(0)) {
                Ok(Some(ev)) => {
                    sidebar.apply_hub_event(ev);
                    if sidebar.should_quit {
                        return Ok(());
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    sidebar.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    break;
                }
            }
        }

        if event::poll(Duration::from_millis(50)).map_err(|e| format!("poll event: {e}"))? {
            match event::read().map_err(|e| format!("read event: {e}"))? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Err(err) = sidebar.handle_key(key, client.as_mut()) {
                        sidebar.set_toast(err);
                    }
                }
                Event::Mouse(mouse) => {
                    if let Err(err) = sidebar.handle_mouse(mouse, client.as_mut()) {
                        sidebar.set_toast(err);
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else {
            match client.poll_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => sidebar.apply_hub_event(ev),
                Ok(None) => {}
                Err(err) => {
                    sidebar.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }
}
