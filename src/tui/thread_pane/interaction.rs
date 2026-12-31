use super::{PaneFocus, ThreadPane};
use crate::keybindings::ShortcutAction;
use crate::protocol::{
    AttentionState, HubClient, HubRequest, HubResponse, SidebarAction, SidebarToggleMode,
    ThreadCommand,
};
use crate::tui::modals::{
    CommandPaletteModal, Modal, ModalOutcome, ModalResult, RequestCardOutcome,
};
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
        if self.review.is_open()
            || self.tree_modal.is_some()
            || self.modal.is_some()
            || self.left_sidebar_overlay.is_some()
        {
            return;
        }
        if self.side_chat.open && !self.side_chat.overlay_dismissed && self.side_chat.focused {
            self.side_chat.composer.handle_paste(pasted);
            self.side_draft_dirty = true;
            self.schedule_draft_save();
        } else if self.focus == PaneFocus::Composer {
            self.composer.handle_paste(pasted);
            self.parent_draft_dirty = true;
            self.schedule_draft_save();
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> Result<(), String> {
        if self.review.is_open() {
            let action = self.review.handle_key(key, client);
            if matches!(action, crate::tui::review::ReviewAction::Return { .. }) {
                if matches!(
                    action,
                    crate::tui::review::ReviewAction::Return { close_pane: true }
                ) && let Some(msg) = self.review.toast().map(str::to_owned)
                {
                    self.set_toast(msg);
                }
                self.review.open = false;
            }
            return Ok(());
        }

        // 0. Full-screen `/tree` overlay intercepts keys first.
        if self.tree_modal.is_some() {
            return self.handle_tree_key(key, client);
        }

        // 0b. Narrow left Sidebar overlay intercepts keys before the main pane.
        if self.left_sidebar_overlay.is_some() {
            return self.handle_left_sidebar_overlay_key(key, client);
        }

        // 1. Active modal intercepts keys next (preserving Composer Draft).
        if let Some(modal) = &mut self.modal {
            match modal.handle_key(key) {
                ModalOutcome::Continue => return Ok(()),
                ModalOutcome::Cancel => {
                    self.side_model_picker_active = false;
                    self.side_skill_picker_active = false;
                    self.side_palette_active = false;
                    self.detach_or_clear_active_job();
                    self.pending_signal_lookup = None;
                    self.modal = None;
                    return Ok(());
                }
                ModalOutcome::Submit(result) => {
                    if !matches!(
                        result,
                        ModalResult::UsageRequest { .. }
                            | ModalResult::ProjectOpsAction(_)
                            | ModalResult::WorkflowAction(_)
                            | ModalResult::DesktopToolsAction(_)
                    ) {
                        self.modal = None;
                    }
                    return self.apply_modal_result(result, client);
                }
            }
        }

        if key.modifiers == KeyModifiers::ALT
            && matches!(key.code, KeyCode::Char('r' | 'd'))
            && self.review_delivery(key.code == KeyCode::Char('r'), client)
        {
            return Ok(());
        }

        // 1b. Configurable navigation shortcuts (docs/plan/chat-navigation.md).
        if let Some(action) = self.shortcuts.match_action(key) {
            match action {
                ShortcutAction::ToggleSidebar => {
                    return self.toggle_left_sidebar(SidebarToggleMode::Toggle, client);
                }
                ShortcutAction::ToggleSideChat => {
                    return self.toggle_side_chat(client);
                }
                ShortcutAction::NewSideChat => {
                    return self.open_new_side_chat(client);
                }
                ShortcutAction::OpenThreads => {
                    return self.open_thread_picker(client);
                }
                ShortcutAction::OpenTree => {
                    return self.open_tree(client);
                }
                ShortcutAction::OpenReview => {
                    return self.open_review_entrypoint(None, None, client);
                }
                ShortcutAction::FocusLeft => {
                    if self.side_chat.open
                        && !self.side_chat.overlay_dismissed
                        && self.side_chat.focused
                    {
                        self.side_chat.focused = false;
                        if self
                            .side_chat
                            .is_overlay(self.last_area.width, self.narrow_side_chat_cols)
                        {
                            self.side_chat.overlay_dismissed = true;
                        }
                    } else if self.in_tmux {
                        // Force-record the departing chat pane before leaving focus for Sidebar.
                        self.notify_tmux_focus(client, true);
                        match client.request(HubRequest::WindowSidebarState {
                            window_id: self.tmux_pane_id.clone(),
                        }) {
                            Ok(HubResponse::WindowSidebarState {
                                has_sidebar: false,
                                window_width,
                            }) if window_width > 0 && window_width < self.narrow_sidebar_cols => {
                                self.open_left_sidebar_overlay(client)?;
                            }
                            Ok(HubResponse::WindowSidebarState {
                                has_sidebar: false, ..
                            }) => {}
                            _ => {
                                let _ = client.request(HubRequest::SidebarAction(
                                    SidebarAction::FocusSidebar {
                                        window_id: self.tmux_pane_id.clone(),
                                    },
                                ));
                            }
                        }
                    } else if self.last_area.width > 0
                        && self.last_area.width < self.narrow_sidebar_cols
                    {
                        self.open_left_sidebar_overlay(client)?;
                    }
                    return Ok(());
                }
                ShortcutAction::FocusRight => {
                    if self.side_chat.open {
                        self.side_chat.overlay_dismissed = false;
                        self.side_chat.focused = true;
                        self.sync_side_request_card();
                        self.maybe_report_side_focus_at_bottom(client);
                    } else if self.thread_id.is_some() && !self.side_chat.siblings.is_empty() {
                        self.toggle_side_chat(client)?;
                    }
                    return Ok(());
                }
            }
        }

        // 1c. When the right Side chat sidebar has focus, route keys independently.
        if self.side_chat.open && !self.side_chat.overlay_dismissed && self.side_chat.focused {
            return self.handle_side_chat_key(key, client);
        }
        // Dismiss a visible unfocused narrow Side chat overlay on Esc so user is never trapped.
        if key.code == KeyCode::Esc
            && self.side_chat.open
            && !self.side_chat.overlay_dismissed
            && self
                .side_chat
                .is_overlay(self.last_area.width, self.narrow_side_chat_cols)
        {
            self.side_chat.overlay_dismissed = true;
            return Ok(());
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

        let was_new_thread_mode = self.composer.new_thread_mode;
        let prev_target = (
            self.env_id.clone(),
            self.thread_id.clone(),
            self.project_id.clone(),
        );
        let prev_draft = self.composer.draft_for_target();
        let prev_opts = self.composer.new_options.clone();
        let action = self.composer.handle_key(
            key,
            project_open,
            &root,
            running,
            queued,
            &mut self.file_index,
            &mut self.skill_index,
        );
        let is_edit_action = !matches!(
            action,
            crate::tui::composer::ComposerAction::SlashCommand { .. }
                | crate::tui::composer::ComposerAction::SubmitPrompt(_)
                | crate::tui::composer::ComposerAction::CreateThread { .. }
        );
        self.handle_composer_action(action, client)?;
        if was_new_thread_mode
            && self.composer.new_thread_mode
            && self.composer.new_options != prev_opts
        {
            self.save_project_defaults_from_composer();
        }
        let same_target = (
            self.env_id.clone(),
            self.thread_id.clone(),
            self.project_id.clone(),
        ) == prev_target;
        if is_edit_action && same_target && self.composer.draft_for_target() != prev_draft {
            if self.composer.draft_for_target().is_empty() && !prev_draft.is_empty() {
                self.clear_composer_draft_guarded(false);
            } else {
                self.parent_draft_dirty = true;
                self.schedule_draft_save();
            }
        }
        Ok(())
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
                self.side_palette_active = false;
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::with_shortcuts(
                    &self.shortcuts.labels,
                )));
            }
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
            KeyCode::Char('r') | KeyCode::Char('R') if !ctrl => {
                let run_id = self
                    .focused_item_idx
                    .and_then(|idx| self.rendered_items_cache.get(idx))
                    .and_then(|item| item.completed_run_id.clone())
                    .or_else(|| {
                        self.rendered_items_cache
                            .iter()
                            .rev()
                            .find_map(|item| item.completed_run_id.clone())
                    });
                if let Some(run_id) = run_id {
                    self.open_review_for_completed_turn(run_id, client)?;
                } else {
                    self.set_toast("No completed Turn to review");
                }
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
        if self.review.is_open() {
            if matches!(
                self.review.handle_mouse(mouse, client),
                crate::tui::review::ReviewAction::Return { .. }
            ) {
                self.review.open = false;
            }
            return Ok(());
        }
        // Block mouse bleed through full-screen `/tree` overlay.
        if let Some(tree) = &mut self.tree_modal {
            let _ = tree.handle_mouse(mouse);
            return Ok(());
        }
        if let Some(overlay) = &mut self.left_sidebar_overlay {
            let overlay_w = self
                .sidebar_width
                .min(self.last_area.width.saturating_sub(4).max(16));
            let rect = Rect::new(
                self.last_area.x,
                self.last_area.y,
                overlay_w,
                self.last_area.height,
            );
            if overlay.inspected_workflow().is_none()
                && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                && !rect_contains(rect, mouse.column, mouse.row)
            {
                self.left_sidebar_overlay = None;
                return Ok(());
            }
            let activated = overlay.handle_overlay_mouse(mouse, client)?;
            if overlay.should_quit {
                self.left_sidebar_overlay = None;
                return Ok(());
            }
            if let Some(row) = activated {
                return self.open_overlay_thread_row(row, client);
            }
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
                    self.side_model_picker_active = false;
                    self.side_skill_picker_active = false;
                    self.side_palette_active = false;
                    self.detach_or_clear_active_job();
                    self.pending_signal_lookup = None;
                    self.modal = None;
                }
                ModalOutcome::Submit(res) => {
                    if !matches!(
                        res,
                        ModalResult::UsageRequest { .. }
                            | ModalResult::ProjectOpsAction(_)
                            | ModalResult::WorkflowAction(_)
                            | ModalResult::DesktopToolsAction(_)
                    ) {
                        self.modal = None;
                    }
                    self.apply_modal_result(res, client)?;
                }
                ModalOutcome::Continue => {}
            }
            return Ok(());
        }

        let side_visible = self.side_chat.open && !self.side_chat.overlay_dismissed;
        let side_is_overlay = self
            .side_chat
            .is_overlay(self.last_area.width, self.narrow_side_chat_cols);
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if side_visible && rect_contains(self.side_chat.area, mouse.column, mouse.row) {
                    self.side_chat.scroll_up(SCROLL_STEP_LINES);
                    self.schedule_scroll_save();
                } else {
                    self.scroll_up(SCROLL_STEP_LINES);
                }
            }
            MouseEventKind::ScrollDown => {
                if side_visible && rect_contains(self.side_chat.area, mouse.column, mouse.row) {
                    self.side_chat.scroll_down(SCROLL_STEP_LINES);
                    self.maybe_report_side_focus_at_bottom(client);
                    self.schedule_scroll_save();
                } else {
                    self.scroll_down(SCROLL_STEP_LINES, client);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let col = mouse.column;
                let row = mouse.row;
                if side_visible && rect_contains(self.side_chat.area, col, row) {
                    self.side_chat.focused = true;
                    self.sync_side_request_card();
                    for (rect, tab_id) in self.side_chat.tab_hitboxes.clone() {
                        if rect_contains(rect, col, row) {
                            return self.select_side_chat(tab_id, client);
                        }
                    }
                    if rect_contains(self.side_chat.composer_area, col, row) {
                        let queued = self
                            .side_chat
                            .snapshot
                            .as_ref()
                            .map(|s| s.queued_messages.as_slice())
                            .unwrap_or(&[]);
                        let prev_opts = self.side_chat.composer.new_options.clone();
                        let action = self.side_chat.composer.handle_mouse(mouse, queued);
                        self.handle_side_composer_action(action, client)?;
                        if self.side_chat.composer.new_options != prev_opts {
                            self.save_workspace_state();
                        }
                    } else if rect_contains(self.side_chat.transcript_area, col, row) {
                        let _ = self.side_chat.toggle_activity_at(col, row);
                    }
                    self.maybe_report_side_focus_at_bottom(client);
                    return Ok(());
                }
                if side_visible && side_is_overlay {
                    self.side_chat.focused = false;
                    self.side_chat.overlay_dismissed = true;
                    return Ok(());
                }
                if side_visible && self.side_chat.focused {
                    self.side_chat.focused = false;
                }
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
                    let was_new = self.composer.new_thread_mode;
                    let prev_opts = self.composer.new_options.clone();
                    let action = self.composer.handle_mouse(mouse, queued);
                    self.handle_composer_action(action, client)?;
                    if was_new
                        && self.composer.new_thread_mode
                        && self.composer.new_options != prev_opts
                    {
                        self.save_project_defaults_from_composer();
                    }
                    return Ok(());
                }
                if rect_contains(self.transcript_area, col, row) {
                    self.focus = PaneFocus::Transcript;
                    if let Some((_, run_id)) = self
                        .review_turn_hitboxes
                        .iter()
                        .find(|(rect, _)| rect_contains(*rect, col, row))
                        .cloned()
                    {
                        self.open_review_for_completed_turn(run_id, client)?;
                        return Ok(());
                    }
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
        let next = (self.scroll_from_bottom + lines).min(max_scroll);
        if next != self.scroll_from_bottom {
            self.scroll_from_bottom = next;
            self.schedule_scroll_save();
        }
    }

    fn scroll_down(&mut self, lines: usize, client: &mut dyn HubClient) {
        let next = self.scroll_from_bottom.saturating_sub(lines);
        if next != self.scroll_from_bottom {
            self.scroll_from_bottom = next;
            self.schedule_scroll_save();
        }
        if self.scroll_from_bottom == 0 {
            self.has_new_messages = false;
            self.maybe_report_focus_at_bottom(client);
        }
    }

    pub(super) fn scroll_to_bottom(&mut self, client: &mut dyn HubClient) {
        let changed = self.scroll_from_bottom != 0;
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        if changed {
            self.schedule_scroll_save();
        }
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

    pub(super) fn perform_copy(&mut self, text: &str, kind_label: &str) {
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
