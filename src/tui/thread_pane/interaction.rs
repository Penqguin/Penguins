use super::{PaneFocus, ThreadPane};
use crate::protocol::{AttentionState, HubClient, HubRequest, ThreadCommand};
use crate::tui::modals::{CommandPaletteModal, Modal, ModalOutcome, RequestCardOutcome};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

const SCROLL_STEP_LINES: usize = 3;

struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ThreadPane {
    pub fn handle_paste(&mut self, pasted: &str) {
        if self.modal.is_none() && self.focus == PaneFocus::Composer {
            self.composer.handle_paste(pasted);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> Result<(), String> {
        // 1. Active modal intercepts keys first (preserving Composer Draft).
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

        // 2. Inline pending request card (ADR-0003).
        if let Some(card) = &mut self.request_card
            && self.focus == PaneFocus::RequestCard
        {
            match card.handle_key(key) {
                RequestCardOutcome::Continue => return Ok(()),
                RequestCardOutcome::Defer => {
                    let req_id = card.request_id().to_owned();
                    self.request_card = None;
                    self.focus = PaneFocus::Composer;
                    if let Some(tid) = self.thread_id.clone() {
                        self.pending_requests
                            .entry(self.env_id.clone())
                            .or_default()
                            .defer(&tid, &req_id);
                        let _ = client.request(HubRequest::ThreadCommand(
                            ThreadCommand::DeferRequest {
                                env_id: self.env_id.clone(),
                                thread_id: tid,
                                request_id: req_id,
                            },
                        ));
                    }
                    self.set_toast("Deferred request (draft kept; /requests to reopen)");
                    return Ok(());
                }
                RequestCardOutcome::Submit(response) => {
                    let req_id = card.request_id().to_owned();
                    return self.dispatch_request_response(&req_id, response, client);
                }
                RequestCardOutcome::Retry => {
                    let req_id = card.request_id().to_owned();
                    if let Some(response) = self.saved_response(&req_id).cloned() {
                        return self.dispatch_request_response(&req_id, response, client);
                    }
                    self.request_card = None;
                    self.focus = PaneFocus::Composer;
                    return Ok(());
                }
            }
        }

        // 3. Transcript navigation keys when PgUp/PgDn or Transcript focus is active.
        if self.focus == PaneFocus::Transcript {
            return self.handle_transcript_key(key, client);
        }

        // Even while Composer is focused, PgUp / PgDn / Ctrl+Y / Alt+Up work smoothly.
        match key.code {
            KeyCode::PageUp => {
                self.scroll_up(self.viewport_height.saturating_sub(2).max(3));
                return Ok(());
            }
            KeyCode::PageDown => {
                self.scroll_down(self.viewport_height.saturating_sub(2).max(3), client);
                return Ok(());
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_last_assistant_reply();
                return Ok(());
            }
            _ => {}
        }

        // 4. Composer keys.
        let project_open = self.project_id.is_some() || !self.project_root.is_empty();
        let running = self.snapshot.as_ref().is_some_and(|s| {
            s.meta.active_run_id.is_some() || s.attention.state == AttentionState::Working
        });
        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        let root = self.project_root.clone();

        let action = self.composer.handle_key(
            key,
            project_open,
            &root,
            running,
            queued,
            &mut self.file_index,
            &mut self.skill_index,
        );
        self.handle_composer_action(action, client)
    }

    fn handle_transcript_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('i') | KeyCode::Tab => {
                self.focus = PaneFocus::Composer;
                self.focused_item_idx = None;
            }
            KeyCode::Char('p') if ctrl => {
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::new()));
            }
            KeyCode::Char('t') if ctrl => self.open_thread_picker(client)?,
            KeyCode::Char('o') if ctrl => self.open_activity_split(client)?,
            KeyCode::Char('g') if !ctrl => {
                let max_scroll = self
                    .total_wrapped_lines
                    .saturating_sub(self.viewport_height);
                self.scroll_from_bottom = max_scroll;
                if !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(0);
                }
            }
            KeyCode::Char('G') => {
                self.scroll_to_bottom(client);
                if !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(self.rendered_items_cache.len() - 1);
                }
            }
            KeyCode::PageUp => self.scroll_up(self.viewport_height.saturating_sub(2).max(3)),
            KeyCode::PageDown => {
                self.scroll_down(self.viewport_height.saturating_sub(2).max(3), client)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !self.rendered_items_cache.is_empty() {
                    let next = match self.focused_item_idx {
                        Some(0) | None => 0,
                        Some(i) => i - 1,
                    };
                    self.focused_item_idx = Some(next);
                }
                self.scroll_up(SCROLL_STEP_LINES);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.rendered_items_cache.is_empty() {
                    let max_idx = self.rendered_items_cache.len() - 1;
                    let next = match self.focused_item_idx {
                        Some(i) => (i + 1).min(max_idx),
                        None => max_idx,
                    };
                    self.focused_item_idx = Some(next);
                }
                self.scroll_down(SCROLL_STEP_LINES, client);
            }
            KeyCode::Enter | KeyCode::Char('o') if !ctrl => {
                if let Some(idx) = self.focused_item_idx
                    && let Some(item) = self.rendered_items_cache.get(idx)
                    && let Some(act_id) = &item.activity_id
                {
                    let id = act_id.clone();
                    if !self.expanded_activity.remove(&id) {
                        self.expanded_activity.insert(id);
                    }
                } else {
                    self.focus = PaneFocus::Composer;
                }
            }
            KeyCode::Char('y') => self.copy_focused_or_last(false),
            KeyCode::Char('Y') => self.copy_focused_or_last(true),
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
                Rect::new(0, 0, 120, 40)
            };
            match modal.handle_mouse(mouse, area) {
                ModalOutcome::Cancel => {
                    self.modal = None;
                }
                ModalOutcome::Submit(res) => {
                    self.modal = None;
                    self.apply_modal_result(res, client)?;
                }
                ModalOutcome::Continue => {}
            }
            return Ok(());
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_up(SCROLL_STEP_LINES);
            }
            MouseEventKind::ScrollDown => {
                self.scroll_down(SCROLL_STEP_LINES, client);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let col = mouse.column;
                let row = mouse.row;
                if rect_contains(self.new_messages_badge_area, col, row) {
                    self.scroll_to_bottom(client);
                    return Ok(());
                }
                if rect_contains(self.composer_area, col, row) {
                    self.focus = PaneFocus::Composer;
                    let queued = self
                        .snapshot
                        .as_ref()
                        .map(|s| s.queued_messages.as_slice())
                        .unwrap_or(&[]);
                    let action = self.composer.handle_mouse(mouse, queued);
                    return self.handle_composer_action(action, client);
                }
                if rect_contains(self.transcript_area, col, row) {
                    self.focus = PaneFocus::Transcript;
                    for hitbox in &self.item_hitboxes {
                        if row >= hitbox.y_start && row < hitbox.y_end {
                            self.focused_item_idx = Some(hitbox.item_idx);
                            if let Some(act_id) = &hitbox.activity_id {
                                let id = act_id.clone();
                                if !self.expanded_activity.remove(&id) {
                                    self.expanded_activity.insert(id);
                                }
                            }
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scroll_up(&mut self, lines: usize) {
        let max_scroll = self
            .total_wrapped_lines
            .saturating_sub(self.viewport_height);
        self.scroll_from_bottom = (self.scroll_from_bottom + lines).min(max_scroll);
    }

    fn scroll_down(&mut self, lines: usize, client: &mut dyn HubClient) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        if self.scroll_from_bottom == 0 {
            self.has_new_messages = false;
            self.maybe_report_focus_at_bottom(client);
        }
    }

    pub(super) fn scroll_to_bottom(&mut self, client: &mut dyn HubClient) {
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        self.maybe_report_focus_at_bottom(client);
    }

    fn copy_focused_or_last(&mut self, prefer_code_block: bool) {
        if let Some(idx) = self.focused_item_idx
            && let Some(item) = self.rendered_items_cache.get(idx)
        {
            if prefer_code_block && let Some(code) = item.code_blocks.last().cloned() {
                self.perform_copy(&code, "code block");
                return;
            }
            if !item.copy_text.is_empty() {
                let text = item.copy_text.clone();
                self.perform_copy(&text, "message");
                return;
            }
        }
        if prefer_code_block
            && let Some(code) = self
                .rendered_items_cache
                .iter()
                .rev()
                .find_map(|item| item.code_blocks.last())
                .cloned()
        {
            self.perform_copy(&code, "code block");
            return;
        }
        self.copy_last_assistant_reply();
    }

    pub(super) fn copy_last_assistant_reply(&mut self) {
        let text = self
            .rendered_items_cache
            .iter()
            .rev()
            .find(|item| item.is_assistant && !item.copy_text.is_empty())
            .map(|item| item.copy_text.clone())
            .or_else(|| {
                self.snapshot.as_ref().and_then(|s| {
                    s.messages
                        .iter()
                        .rev()
                        .find(|m| m.role == "assistant" && !m.text.trim().is_empty())
                        .map(|m| m.text.clone())
                })
            });
        match text {
            Some(body) => self.perform_copy(&body, "assistant reply"),
            None => self.set_toast("Nothing to copy"),
        }
    }

    fn perform_copy(&mut self, text: &str, kind_label: &str) {
        let outcome = if let Some(sink) = &self.osc52_sink {
            let mut writer = SharedWriter(Arc::clone(sink));
            self.clipboard
                .copy_with_fallback(text, &mut writer, self.in_tmux, true)
        } else {
            self.clipboard.copy_to_stdout(text, true)
        };
        match outcome {
            Ok(_) => self.set_toast(format!(
                "Copied {kind_label} ({} chars)",
                text.chars().count()
            )),
            Err(err) => self.set_toast(format!("Copy failed: {err}")),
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
