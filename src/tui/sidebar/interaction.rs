use super::{Sidebar, SidebarRow};
use crate::protocol::{HubClient, HubRequest, HubResponse, SidebarAction};
use crate::tui::modals::{ArchiveDeleteModal, Modal, ModalOutcome, ModalResult, RenameThreadModal};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use std::time::{Duration, Instant};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);

impl Sidebar {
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
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}
