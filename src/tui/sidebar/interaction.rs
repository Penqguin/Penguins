use super::view::thread_indent_cols;
use super::{Sidebar, SidebarRow, WorkflowInspector};
use crate::keybindings::ShortcutAction;
use crate::protocol::{HubClient, HubRequest, HubResponse, SidebarAction, SidebarToggleMode};
use crate::tui::modals::{ArchiveDeleteModal, Modal, ModalOutcome, ModalResult, RenameThreadModal};
use crate::tui::thread_search::SidebarSection;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use std::time::{Duration, Instant};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);

impl Sidebar {
    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> Result<(), String> {
        if let Some(inspector) = &self.workflow_inspector {
            if let Some(action) = inspector.handle_action_key(key) {
                self.pending_workflow_action = Some(action);
                self.workflow_inspector = None;
                return Ok(());
            }
            if inspector.handle_key(key) {
                self.workflow_inspector = None;
            }
            return Ok(());
        }
        if let Some(modal) = &mut self.modal {
            match modal.handle_key(key) {
                ModalOutcome::Continue => return Ok(()),
                ModalOutcome::Cancel => {
                    self.detach_or_clear_workflow_job();
                    self.modal = None;
                    return Ok(());
                }
                ModalOutcome::Submit(result) => {
                    if !matches!(result, ModalResult::WorkflowAction(_)) {
                        self.modal = None;
                    }
                    return self.apply_modal_result(result, client);
                }
            }
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let has_mod = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if self.filter_active {
            return self.handle_filter_key(key);
        }

        if let Some(action) = self.shortcuts.match_action(key) {
            match action {
                ShortcutAction::ToggleSidebar => {
                    return self.dispatch_action(
                        SidebarAction::ToggleSidebar {
                            window_id: self.tmux_pane_id.clone(),
                            mode: SidebarToggleMode::Toggle,
                        },
                        client,
                    );
                }
                ShortcutAction::FocusRight => {
                    return self.dispatch_action(
                        SidebarAction::FocusLastChatPane {
                            window_id: self.tmux_pane_id.clone(),
                        },
                        client,
                    );
                }
                ShortcutAction::OpenTree => {
                    return self.dispatch_action(SidebarAction::OpenTree, client);
                }
                ShortcutAction::OpenReview => {
                    if let Some(SidebarRow::Thread { env_id, meta, .. }) =
                        self.selected_row().cloned()
                    {
                        return self.dispatch_action(
                            SidebarAction::OpenReview {
                                env_id,
                                thread_id: meta.thread_id,
                            },
                            client,
                        );
                    }
                    self.set_toast("Select a Thread row to open review");
                    return Ok(());
                }
                ShortcutAction::OpenThreads => {
                    return self.dispatch_action(SidebarAction::OpenThreads, client);
                }
                ShortcutAction::ToggleSideChat => {
                    return self.dispatch_action(SidebarAction::ToggleSideChat, client);
                }
                ShortcutAction::NewSideChat => {
                    return self.dispatch_action(SidebarAction::NewSideChat, client);
                }
                ShortcutAction::FocusLeft => return Ok(()),
            }
        }

        match key.code {
            KeyCode::Char('c' | 'd')
                if ctrl && !alt && !key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.should_quit = true;
            }
            KeyCode::Char('q') if !has_mod => {
                self.should_quit = true;
            }
            KeyCode::Char('j') | KeyCode::Down if !has_mod => {
                self.move_selection(1);
            }
            KeyCode::Char('k') | KeyCode::Up if !has_mod => {
                self.move_selection(-1);
            }
            KeyCode::Char('/') if !has_mod => {
                if !self.is_filtering() {
                    self.pre_search_selection =
                        self.rows.get(self.selected).map(SidebarRow::identity);
                }
                self.filter_active = true;
            }
            KeyCode::Esc if !has_mod && !self.filter_query.is_empty() => {
                self.clear_filter();
            }
            KeyCode::Left | KeyCode::Char('h') if !has_mod => {
                self.collapse_selected();
            }
            KeyCode::Right | KeyCode::Char('l') if !has_mod => {
                self.expand_selected();
            }
            KeyCode::Char(' ') if !has_mod => {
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
            KeyCode::Enter if !has_mod => match self.selected_row().cloned() {
                Some(SidebarRow::Thread { env_id, meta, .. }) => {
                    let action = if meta.is_side_chat()
                        && let Some(parent_id) = meta.effective_parent_id()
                    {
                        SidebarAction::OpenWithSideChat {
                            env_id,
                            parent_thread_id: parent_id.to_owned(),
                            side_chat_id: meta.thread_id,
                        }
                    } else {
                        SidebarAction::Open {
                            env_id,
                            thread_id: meta.thread_id,
                        }
                    };
                    self.dispatch_action(action, client)?;
                }
                Some(SidebarRow::Section {
                    env_id, section, ..
                }) => self.toggle_section(&env_id, section),
                Some(SidebarRow::Project {
                    env_id, project_id, ..
                }) => {
                    self.toggle_project_collapse(&env_id, &project_id);
                }
                Some(SidebarRow::Workflow(wf)) => {
                    let mut inspector = WorkflowInspector::from_snapshot(wf, &self.snapshot);
                    inspector.set_local_actions_enabled(self.local_workflow_actions_enabled);
                    self.workflow_inspector = Some(inspector);
                }
                _ => {}
            },
            KeyCode::Char('v') if !has_mod => {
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
            KeyCode::Char('s') if !has_mod => {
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
            KeyCode::Char('w') if !has_mod => {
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
            KeyCode::Char('n') if !has_mod => {
                if let Some((env_id, project_id)) = self.selected_env_and_project() {
                    self.dispatch_action(
                        SidebarAction::NewThread {
                            env_id,
                            project_id,
                            show_startup_art: false,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('b') if !has_mod => {
                let current_thread_id = self
                    .selected_row()
                    .and_then(SidebarRow::thread_id)
                    .map(str::to_owned);
                self.dispatch_action(SidebarAction::NextBlocked { current_thread_id }, client)?;
            }
            KeyCode::Char('t') if !has_mod => {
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
            KeyCode::Char('d') if !has_mod => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.dispatch_action(
                        SidebarAction::OpenReview {
                            env_id,
                            thread_id: meta.thread_id,
                        },
                        client,
                    )?;
                }
            }
            KeyCode::Char('r') if !has_mod => {
                if let Some(SidebarRow::Thread { env_id, meta, .. }) = self.selected_row().cloned()
                {
                    self.modal = Some(Modal::RenameThread(RenameThreadModal::new(
                        env_id,
                        meta.thread_id,
                        &meta.title,
                    )));
                }
            }
            KeyCode::Char('x') if !has_mod => {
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
                self.clear_filter();
            }
            KeyCode::Enter => {
                self.filter_active = false;
                if !self.is_filtering() {
                    self.pre_search_selection = None;
                }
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
        let _ = self.handle_mouse_impl(mouse, client, true)?;
        Ok(())
    }

    /// Handles a mouse event inside a host overlay without dispatching `Open`/`OpenWithSideChat`,
    /// returning the double-clicked thread row so the host can dismiss and focus directly like `Enter`.
    pub fn handle_overlay_mouse(
        &mut self,
        mouse: MouseEvent,
        client: &mut dyn HubClient,
    ) -> Result<Option<SidebarRow>, String> {
        self.handle_mouse_impl(mouse, client, false)
    }

    fn handle_mouse_impl(
        &mut self,
        mouse: MouseEvent,
        client: &mut dyn HubClient,
        dispatch_open: bool,
    ) -> Result<Option<SidebarRow>, String> {
        if !self.mouse_enabled {
            return Ok(None);
        }
        if let Some(inspector) = &self.workflow_inspector {
            let area = if self.last_area.width > 0 && self.last_area.height > 0 {
                self.last_area
            } else {
                Rect::new(0, 0, 80, 30)
            };
            if inspector.handle_mouse(mouse, area) {
                self.workflow_inspector = None;
            }
            return Ok(None);
        }
        if let Some(modal) = &mut self.modal {
            let area = if self.last_area.width > 0 && self.last_area.height > 0 {
                self.last_area
            } else {
                Rect::new(0, 0, 80, 30)
            };
            match modal.handle_mouse(mouse, area) {
                ModalOutcome::Cancel => {
                    self.detach_or_clear_workflow_job();
                    self.modal = None;
                }
                ModalOutcome::Submit(res) => {
                    if !matches!(res, ModalResult::WorkflowAction(_)) {
                        self.modal = None;
                    }
                    self.apply_modal_result(res, client)?;
                }
                ModalOutcome::Continue => {}
            }
            return Ok(None);
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => self.move_selection(-1),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                if !rect_contains(self.list_area, mouse.column, mouse.row) {
                    return Ok(None);
                }
                let rel_row = (mouse.row - self.list_area.y) as usize;
                let idx = self.scroll_offset + rel_row;
                if idx >= self.rows.len() {
                    return Ok(None);
                }
                self.selected = idx;

                let row = self.rows[idx].clone();
                let identity = row.identity();
                let is_double = self.last_click.take().is_some_and(|(previous, at)| {
                    previous == identity && at.elapsed() <= DOUBLE_CLICK_WINDOW
                });
                match row {
                    SidebarRow::Section {
                        env_id, section, ..
                    } => self.toggle_section(&env_id, section),
                    SidebarRow::Project {
                        env_id, project_id, ..
                    } => {
                        self.toggle_project_collapse(&env_id, &project_id);
                    }
                    SidebarRow::Thread {
                        env_id,
                        section,
                        meta,
                        depth,
                        has_children,
                        ..
                    } => {
                        let chevron_x =
                            self.list_area.x + thread_indent_cols(section, depth) as u16;
                        if has_children && mouse.column <= chevron_x.saturating_add(1) {
                            self.toggle_thread_expand(&meta.thread_id);
                        } else if is_double {
                            if !dispatch_open {
                                return Ok(Some(self.rows[idx].clone()));
                            }
                            let action = if meta.is_side_chat()
                                && let Some(parent_id) = meta.effective_parent_id()
                            {
                                SidebarAction::OpenWithSideChat {
                                    env_id,
                                    parent_thread_id: parent_id.to_owned(),
                                    side_chat_id: meta.thread_id,
                                }
                            } else {
                                SidebarAction::Open {
                                    env_id,
                                    thread_id: meta.thread_id,
                                }
                            };
                            self.dispatch_action(action, client)?;
                        } else {
                            self.last_click = Some((identity, Instant::now()));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(None)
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
                self.filter_active = false;
                self.filter_query.clear();
                self.pre_search_selection = None;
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
            ModalResult::WorkflowAction(action) => {
                self.apply_workflow_modal_action(action, client);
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
        if self.selected >= self.rows.len() {
            self.selected = if delta < 0 { self.rows.len() - 1 } else { 0 };
            return;
        }
        let len = self.rows.len() as isize;
        let next = (self.selected as isize + delta).clamp(0, len - 1) as usize;
        self.selected = next;
    }

    fn toggle_section(&mut self, env_id: &str, section: SidebarSection) {
        if self.is_filtering() {
            return;
        }
        let collapsed = self.is_section_collapsed(env_id, section);
        self.set_section_collapsed(env_id, section, !collapsed);
        self.rebuild_rows();
    }

    fn toggle_project_collapse(&mut self, env_id: &str, project_id: &str) {
        if self.is_filtering() {
            return;
        }
        let key = (env_id.to_owned(), project_id.to_owned());
        if !self.collapsed_projects.remove(&key) {
            self.collapsed_projects.insert(key);
        }
        self.rebuild_rows();
    }

    fn toggle_thread_expand(&mut self, thread_id: &str) {
        if self.is_filtering() {
            return;
        }
        if !self.expanded_threads.remove(thread_id) {
            self.expanded_threads.insert(thread_id.to_owned());
        }
        self.rebuild_rows();
    }

    fn collapse_selected(&mut self) {
        if self.is_filtering() {
            return;
        }
        match self.selected_row().cloned() {
            Some(SidebarRow::Section {
                env_id,
                section,
                collapsed: false,
                ..
            }) => {
                self.set_section_collapsed(&env_id, section, true);
                self.rebuild_rows();
            }
            Some(SidebarRow::Project {
                env_id,
                project_id,
                collapsed,
                ..
            }) => {
                if !collapsed {
                    self.collapsed_projects.insert((env_id, project_id));
                    self.rebuild_rows();
                } else {
                    self.set_section_collapsed(&env_id, SidebarSection::Running, true);
                    self.rebuild_rows();
                    if let Some(pos) = self.rows.iter().position(|r| {
                        matches!(
                            r,
                            SidebarRow::Section {
                                env_id: e,
                                section: SidebarSection::Running,
                                ..
                            } if e == &env_id
                        )
                    }) {
                        self.selected = pos;
                    }
                }
            }
            Some(SidebarRow::Thread {
                env_id,
                section,
                meta,
                has_children,
                expanded,
                project_id,
                ..
            }) => {
                if has_children && expanded {
                    self.expanded_threads.remove(&meta.thread_id);
                    self.rebuild_rows();
                } else if let Some(parent_id) = meta.effective_parent_id() {
                    let parent_id = parent_id.to_owned();
                    self.expanded_threads.remove(&parent_id);
                    self.rebuild_rows();
                    self.select_thread_if_visible(&parent_id);
                } else if section == SidebarSection::Running {
                    self.collapsed_projects
                        .insert((env_id.clone(), project_id.clone()));
                    self.rebuild_rows();
                    if let Some(pos) = self.rows.iter().position(|r| {
                        matches!(
                            r,
                            SidebarRow::Project { env_id: e, project_id: pid, .. }
                            if e == &env_id && pid == &project_id
                        )
                    }) {
                        self.selected = pos;
                    }
                } else {
                    self.set_section_collapsed(&env_id, section, true);
                    self.rebuild_rows();
                    if let Some(pos) = self.rows.iter().position(|r| {
                        matches!(
                            r,
                            SidebarRow::Section { env_id: e, section: s, .. }
                            if e == &env_id && s == &section
                        )
                    }) {
                        self.selected = pos;
                    }
                }
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self) {
        if self.is_filtering() {
            return;
        }
        match self.selected_row().cloned() {
            Some(SidebarRow::Section {
                env_id,
                section,
                collapsed: true,
                ..
            }) => {
                self.set_section_collapsed(&env_id, section, false);
                self.rebuild_rows();
            }
            Some(SidebarRow::Project {
                env_id,
                project_id,
                collapsed: true,
                ..
            }) => {
                self.collapsed_projects.remove(&(env_id, project_id));
                self.rebuild_rows();
            }
            Some(SidebarRow::Thread {
                meta,
                has_children: true,
                expanded: false,
                ..
            }) => {
                self.expanded_threads.insert(meta.thread_id);
                self.rebuild_rows();
            }
            _ => {}
        }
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
