//! Keyboard and mouse input handling for the shared Thread code review UI (Phase 2).

use super::diff_view::{DiffRowKind, resolve_range_anchor};
use super::overlays::{BaselineSelectorState, CommentEditorOutcome, ReviewCommentEditor};
use super::{ReviewAction, ReviewFocus, ReviewRenderMode, ReviewWorkspace, file_version_key};
use crate::one_line;
use crate::protocol::HubClient;
use crate::review::CommentAnchor;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

impl ReviewWorkspace {
    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> ReviewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let has_mod = ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER);

        if self.help_open {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Enter | KeyCode::Char('q') => {
                    self.help_open = false;
                }
                KeyCode::Char('c') if ctrl => {
                    self.help_open = false;
                }
                _ => {}
            }
            return ReviewAction::None;
        }

        if self.review_preview.is_some() {
            return self.handle_preview_key(key, client);
        }

        if self.comment_editor.is_some() {
            let outcome = self.comment_editor.as_mut().unwrap().handle_key(key);
            match outcome {
                CommentEditorOutcome::Continue => {}
                CommentEditorOutcome::Cancel => {
                    self.comment_editor = None;
                }
                CommentEditorOutcome::Save(draft) => {
                    let saved = self.save_or_update_comment(draft);
                    if saved {
                        self.comment_editor = None;
                    } else if let Some(editor) = self.comment_editor.as_mut() {
                        editor.error = Some(
                            "Comment changed elsewhere; your draft is still open. Refresh or reconcile it before saving.".into(),
                        );
                    }
                }
                CommentEditorOutcome::SaveAndSend(draft) => {
                    let existing_id = draft.existing_id.clone();
                    if self.save_or_update_comment(draft) {
                        self.comment_editor = None;
                        let target_id = existing_id.or_else(|| {
                            self.active_session()
                                .and_then(|s| s.comments.last())
                                .map(|c| c.id.clone())
                        });
                        if let Some(comment_id) = target_id {
                            self.open_immediate_comment_preview(comment_id);
                        }
                    } else if let Some(editor) = self.comment_editor.as_mut() {
                        editor.error = Some(
                            "Comment changed elsewhere; your draft is still open. Refresh or reconcile it before saving.".into(),
                        );
                    }
                }
                CommentEditorOutcome::Reattach { id, .. } => {
                    self.comment_editor = None;
                    self.start_reattach_comment(&id);
                }
                CommentEditorOutcome::Delete {
                    id,
                    original_comment,
                } => {
                    if self.delete_comment(&id, original_comment.as_ref()) {
                        self.comment_editor = None;
                    } else if let Some(editor) = self.comment_editor.as_mut() {
                        editor.error = Some(
                            "Comment changed elsewhere; your editor draft is still open.".into(),
                        );
                    }
                }
            }
            return ReviewAction::None;
        }

        if self.baseline_menu.is_some() {
            return self.handle_baseline_menu_key(key, client);
        }

        if self.search_active {
            return self.handle_search_key(key);
        }

        if self.active_error().is_some() {
            return match key.code {
                KeyCode::Esc => ReviewAction::Return { close_pane: false },
                KeyCode::Char('q') if !has_mod => ReviewAction::Return { close_pane: true },
                KeyCode::Char('r') if !has_mod => {
                    self.refresh_active(client);
                    ReviewAction::None
                }
                KeyCode::Char('P') if !alt && !ctrl => {
                    self.toggle_pin(client);
                    ReviewAction::None
                }
                KeyCode::Char('f') if !has_mod => self.trigger_fullscreen(),
                _ => ReviewAction::None,
            };
        }

        // Two-key `gg` sequence resets unless this key is another `'g'`.
        if key.code != KeyCode::Char('g') || has_mod {
            self.pending_g = false;
        }

        if ctrl && !alt {
            match key.code {
                KeyCode::Char('d') => {
                    self.scroll_half_page(true);
                    return ReviewAction::None;
                }
                KeyCode::Char('u') => {
                    self.scroll_half_page(false);
                    return ReviewAction::None;
                }
                KeyCode::Char('b') => {
                    self.toggle_navigator();
                    return ReviewAction::None;
                }
                KeyCode::Char('n') => {
                    self.jump_search_match(true);
                    return ReviewAction::None;
                }
                KeyCode::Char('p') => {
                    self.jump_search_match(false);
                    return ReviewAction::None;
                }
                KeyCode::Char('r') => {
                    return self.reconcile_active_pending(client);
                }
                _ => {}
            }
        }

        if alt && !ctrl && key.code == KeyCode::Char('d') {
            return self.dismiss_active_pending(client);
        }

        match key.code {
            KeyCode::PageDown => self.scroll_half_page(true),
            KeyCode::PageUp => self.scroll_half_page(false),
            KeyCode::Tab => self.switch_focus(),
            KeyCode::Char('\\') if !has_mod => self.toggle_navigator(),
            KeyCode::Char('?') if !ctrl && !alt => {
                self.help_open = true;
            }
            KeyCode::Char('/') if !has_mod => {
                self.search_active = true;
            }
            KeyCode::Char('>') if !ctrl && !alt => self.jump_search_match(true),
            KeyCode::Char('<') if !ctrl && !alt => self.jump_search_match(false),
            KeyCode::Char('j') | KeyCode::Down if !has_mod => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up if !has_mod => self.move_cursor(-1),
            KeyCode::Char('g') if !has_mod => {
                if self.pending_g {
                    self.pending_g = false;
                    self.jump_to_edge(false);
                } else {
                    self.pending_g = true;
                }
            }
            KeyCode::Char('G') if !ctrl && !alt => self.jump_to_edge(true),
            KeyCode::Char('n') if !has_mod => self.jump_hunk(true),
            KeyCode::Char('p') if !has_mod => self.jump_hunk(false),
            KeyCode::Char(']') if !ctrl && !alt => self.jump_file(true),
            KeyCode::Char('[') if !ctrl && !alt => self.jump_file(false),
            KeyCode::Enter | KeyCode::Char('z') if !has_mod => {
                if self.reattach_target.is_some() && key.code == KeyCode::Enter {
                    self.apply_reattach_at_cursor();
                } else {
                    self.toggle_collapse_or_open_diff(key.code == KeyCode::Enter);
                }
            }
            KeyCode::Char(' ') if !has_mod => self.toggle_viewed_current(),
            KeyCode::Char('m') if !has_mod => self.mark_viewed_and_advance(),
            KeyCode::Char('v') if !has_mod => self.toggle_visual_selection(),
            KeyCode::Char('c') if !has_mod => {
                if self.reattach_target.is_some() {
                    self.apply_reattach_at_cursor();
                } else {
                    self.open_comment_editor();
                }
            }
            KeyCode::Char('a') if !has_mod => self.start_reattach_at_cursor(),
            KeyCode::Char('D') if !ctrl && !alt => self.discard_comment_at_cursor(),
            KeyCode::Char('s') if !has_mod => {
                self.open_action_preview(crate::review::ReviewActionKind::SendFeedback);
            }
            KeyCode::Char('R') if !ctrl && !alt => {
                self.open_action_preview(crate::review::ReviewActionKind::RequestChanges);
            }
            KeyCode::Char('M') if !ctrl && !alt => {
                self.open_action_preview(crate::review::ReviewActionKind::MarkReviewed);
            }
            KeyCode::Char('b') if !has_mod => self.open_baseline_selector(client),
            KeyCode::Char('P') if !ctrl && !alt => self.toggle_pin(client),
            KeyCode::Char('r') if !has_mod => self.refresh_active(client),
            KeyCode::Char('X') if !ctrl && !alt => self.cleanup_active_history(),
            KeyCode::Char('f') if !has_mod => return self.trigger_fullscreen(),
            KeyCode::Esc => {
                if self.reattach_target.is_some() {
                    self.cancel_reattach();
                    return ReviewAction::None;
                }
                if let Some(sess) = self.active_session_mut()
                    && sess.visual_anchor.take().is_some()
                {
                    return ReviewAction::None;
                }
                let _ = self.flush_persistence();
                return ReviewAction::Return { close_pane: false };
            }
            KeyCode::Char('q') if !has_mod => {
                if let Err(err) = self.flush_persistence() {
                    self.set_toast(format!("Save conflict/error (kept open): {err}"));
                    return ReviewAction::None;
                }
                return ReviewAction::Return { close_pane: true };
            }
            _ => {}
        }
        ReviewAction::None
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, client: &mut dyn HubClient) -> ReviewAction {
        if !self.mouse_enabled
            || self.help_open
            || self.baseline_menu.is_some()
            || self.comment_editor.is_some()
            || self.review_preview.is_some()
            || self.active_error().is_some()
        {
            return ReviewAction::None;
        }
        let col = mouse.column;
        let row = mouse.row;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if rect_contains(self.nav_area, col, row) {
                    if let Some(sess) = self.active_session_mut() {
                        sess.focus = ReviewFocus::Navigator;
                        sess.nav_scroll = sess.nav_scroll.saturating_sub(3);
                    }
                    self.mark_active_ui_dirty();
                } else {
                    self.scroll_diff_viewport(-3);
                }
            }
            MouseEventKind::ScrollDown => {
                if rect_contains(self.nav_area, col, row) {
                    if let Some(sess) = self.active_session_mut() {
                        sess.focus = ReviewFocus::Navigator;
                        let max_nav = sess.snapshot.files.len().saturating_sub(1);
                        sess.nav_scroll = (sess.nav_scroll + 3).min(max_nav);
                    }
                    self.mark_active_ui_dirty();
                } else {
                    self.scroll_diff_viewport(3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let nav_inner = inner_of(self.nav_area, false, true);
                let diff_inner = inner_of(self.diff_area, true, false);
                if rect_contains(nav_inner, col, row) {
                    let rel = (row - nav_inner.y) as usize;
                    if let Some(sess) = self.active_session_mut() {
                        sess.focus = ReviewFocus::Navigator;
                        let target = sess.nav_scroll + rel;
                        if target < sess.snapshot.files.len() {
                            sess.selected_file_idx = target;
                            if let Some(hdr) = sess.file_header_row(target) {
                                sess.diff_cursor = hdr;
                                sess.diff_scroll = hdr;
                            }
                        }
                    }
                    self.mark_active_ui_dirty();
                } else if rect_contains(diff_inner, col, row) {
                    let rel = (row - diff_inner.y) as usize;
                    if let Some(sess) = self.active_session_mut() {
                        sess.focus = ReviewFocus::Diff;
                        let target = sess.diff_scroll + rel;
                        if target < sess.rows.len() {
                            sess.diff_cursor = target;
                            sess.sync_selected_file_from_cursor();
                            if sess.rows[target].is_file_header() {
                                let path = sess.rows[target].path.clone();
                                if !sess.collapsed_files.remove(&path) {
                                    sess.collapsed_files.insert(path);
                                }
                                sess.rebuild_rows();
                            }
                        }
                    }
                    self.mark_active_ui_dirty();
                } else {
                    let _ = client;
                }
            }
            _ => {}
        }
        ReviewAction::None
    }

    fn trigger_fullscreen(&mut self) -> ReviewAction {
        match self.mode {
            ReviewRenderMode::StandaloneFullscreen => {
                self.set_toast("Standalone review is fullscreen (Esc returns to chat)");
                ReviewAction::None
            }
            ReviewRenderMode::TmuxPane { .. } => ReviewAction::ToggleFullscreen,
        }
    }

    fn handle_baseline_menu_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> ReviewAction {
        let Some(menu) = self.baseline_menu.as_mut() else {
            return ReviewAction::None;
        };
        if menu.custom_branch_active {
            match key.code {
                KeyCode::Esc => {
                    menu.custom_branch_active = false;
                }
                KeyCode::Backspace => {
                    menu.custom_input.pop();
                }
                KeyCode::Enter => {
                    let raw = menu.custom_input.trim().to_owned();
                    if raw.is_empty() {
                        self.set_toast("Enter a branch name or commit OID");
                    } else if let Some(scope) = BaselineSelectorState::scope_for_choice(
                        &super::overlays::BaselineChoice::Branch(None),
                        &raw,
                    ) {
                        self.switch_scope(scope, client);
                    }
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control() =>
                {
                    menu.custom_input.push(c);
                }
                _ => {}
            }
            return ReviewAction::None;
        }

        match key.code {
            KeyCode::Esc => {
                self.baseline_menu = None;
            }
            KeyCode::Up | KeyCode::Char('k') if !menu.options.is_empty() => {
                menu.selected = if menu.selected == 0 {
                    menu.options.len() - 1
                } else {
                    menu.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if !menu.options.is_empty() => {
                menu.selected = (menu.selected + 1) % menu.options.len();
            }
            KeyCode::Enter => {
                let Some(opt) = menu.options.get(menu.selected).cloned() else {
                    self.baseline_menu = None;
                    return ReviewAction::None;
                };
                if matches!(opt.choice, super::overlays::BaselineChoice::Branch(None)) {
                    menu.custom_branch_active = true;
                } else if let Some(scope) =
                    BaselineSelectorState::scope_for_choice(&opt.choice, &menu.custom_input)
                {
                    self.switch_scope(scope, client);
                }
            }
            _ => {}
        }
        ReviewAction::None
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> ReviewAction {
        match key.code {
            KeyCode::Esc => {
                self.search_active = false;
                if let Some(sess) = self.active_session_mut() {
                    sess.search_query.clear();
                    sess.recompute_search_matches();
                }
            }
            KeyCode::Enter => {
                self.search_active = false;
                self.jump_to_current_search_match();
            }
            KeyCode::Backspace => {
                if let Some(sess) = self.active_session_mut() {
                    sess.search_query.pop();
                    sess.recompute_search_matches();
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                if let Some(sess) = self.active_session_mut() {
                    sess.search_query.push(c);
                    sess.recompute_search_matches();
                }
            }
            _ => {}
        }
        ReviewAction::None
    }

    fn jump_to_current_search_match(&mut self) {
        let (moved, no_matches) = {
            let Some(sess) = self.active_session_mut() else {
                return;
            };
            if let Some(&row_idx) = sess.search_matches.get(sess.search_match_idx) {
                let before = (
                    sess.focus,
                    sess.diff_cursor,
                    sess.diff_scroll,
                    sess.selected_file_idx,
                );
                sess.focus = ReviewFocus::Diff;
                sess.diff_cursor = row_idx;
                sess.diff_scroll = row_idx.saturating_sub(2);
                sess.sync_selected_file_from_cursor();
                let after = (
                    sess.focus,
                    sess.diff_cursor,
                    sess.diff_scroll,
                    sess.selected_file_idx,
                );
                (before != after, false)
            } else {
                (false, !sess.search_query.trim().is_empty())
            }
        };
        if moved {
            self.mark_active_ui_dirty();
        }
        if no_matches {
            let sess = self.active_session().expect("active session checked above");
            let q = one_line(&sess.search_query);
            self.set_toast(format!("No matches for \"{q}\""));
        }
    }

    fn jump_search_match(&mut self, forward: bool) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.search_matches.is_empty() {
            self.set_toast("No active search matches");
            return;
        }
        if forward {
            sess.search_match_idx = (sess.search_match_idx + 1) % sess.search_matches.len();
        } else {
            sess.search_match_idx = if sess.search_match_idx == 0 {
                sess.search_matches.len() - 1
            } else {
                sess.search_match_idx - 1
            };
        }
        self.jump_to_current_search_match();
    }

    fn switch_focus(&mut self) {
        let narrow = self.last_area.width > 0 && self.last_area.width < 78;
        if !narrow && !self.layout_prefs.navigator_open {
            self.layout_prefs.navigator_open = true;
            self.save_layout();
        }
        if let Some(sess) = self.active_session_mut() {
            sess.focus = match sess.focus {
                ReviewFocus::Navigator => ReviewFocus::Diff,
                ReviewFocus::Diff => ReviewFocus::Navigator,
            };
        }
        self.mark_active_ui_dirty();
    }

    fn move_cursor(&mut self, delta: isize) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Navigator {
            if sess.snapshot.files.is_empty() {
                return;
            }
            let len = sess.snapshot.files.len() as isize;
            let next = (sess.selected_file_idx as isize + delta).clamp(0, len - 1) as usize;
            sess.selected_file_idx = next;
            if let Some(hdr) = sess.file_header_row(next) {
                sess.diff_cursor = hdr;
                sess.diff_scroll = hdr;
            }
            self.mark_active_ui_dirty();
            return;
        }

        if sess.rows.is_empty() {
            return;
        }
        let len = sess.rows.len() as isize;
        let next = (sess.diff_cursor as isize + delta).clamp(0, len - 1) as usize;
        sess.diff_cursor = next;
        sess.sync_selected_file_from_cursor();
        self.mark_active_ui_dirty();
    }

    fn scroll_half_page(&mut self, down: bool) {
        let half = (self.diff_viewport_height / 2).max(4) as isize;
        self.move_cursor(if down { half } else { -half });
        let vp = self.diff_viewport_height.max(1);
        if let Some(sess) = self.active_session_mut()
            && sess.focus == ReviewFocus::Diff
            && !sess.rows.is_empty()
        {
            let max_scroll = sess.rows.len().saturating_sub(vp);
            if down {
                sess.diff_scroll = (sess.diff_scroll + half as usize).min(max_scroll);
            } else {
                sess.diff_scroll = sess.diff_scroll.saturating_sub(half as usize);
            }
        }
        self.mark_active_ui_dirty();
    }

    fn scroll_diff_viewport(&mut self, delta: isize) {
        let vp = self.diff_viewport_height.max(1);
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.rows.is_empty() {
            return;
        }
        let max_scroll = sess.rows.len().saturating_sub(vp);
        let next_scroll =
            (sess.diff_scroll as isize + delta).clamp(0, max_scroll as isize) as usize;
        sess.diff_scroll = next_scroll;
        if sess.diff_cursor < next_scroll {
            sess.diff_cursor = next_scroll;
        } else if sess.diff_cursor >= next_scroll + vp {
            sess.diff_cursor = (next_scroll + vp - 1).min(sess.rows.len() - 1);
        }
        sess.sync_selected_file_from_cursor();
        self.mark_active_ui_dirty();
    }

    fn jump_to_edge(&mut self, end: bool) {
        let viewport_h = self.diff_viewport_height;
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Navigator {
            if sess.snapshot.files.is_empty() {
                return;
            }
            let target = if end {
                sess.snapshot.files.len() - 1
            } else {
                0
            };
            sess.selected_file_idx = target;
            if let Some(hdr) = sess.file_header_row(target) {
                sess.diff_cursor = hdr;
                sess.diff_scroll = hdr;
            }
            self.mark_active_ui_dirty();
            return;
        }
        if sess.rows.is_empty() {
            return;
        }
        let target = if end { sess.rows.len() - 1 } else { 0 };
        sess.diff_cursor = target;
        sess.diff_scroll = if end {
            target.saturating_sub(viewport_h.saturating_sub(1))
        } else {
            0
        };
        sess.sync_selected_file_from_cursor();
        self.mark_active_ui_dirty();
    }

    fn jump_hunk(&mut self, forward: bool) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        sess.focus = ReviewFocus::Diff;
        if sess.rows.is_empty() {
            return;
        }
        let target = if forward {
            sess.rows
                .iter()
                .enumerate()
                .skip(sess.diff_cursor + 1)
                .find_map(|(idx, r)| r.is_hunk_header().then_some(idx))
        } else {
            sess.rows[..sess.diff_cursor]
                .iter()
                .enumerate()
                .rev()
                .find_map(|(idx, r)| r.is_hunk_header().then_some(idx))
        };
        if let Some(idx) = target {
            sess.diff_cursor = idx;
            sess.diff_scroll = idx.saturating_sub(2);
            sess.sync_selected_file_from_cursor();
            self.mark_active_ui_dirty();
        } else {
            self.set_toast(if forward {
                "At last hunk"
            } else {
                "At first hunk"
            });
        }
    }

    fn jump_file(&mut self, forward: bool) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.snapshot.files.is_empty() {
            return;
        }
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let last = sess.snapshot.files.len() - 1;
        let next = if forward {
            if sess.selected_file_idx >= last {
                self.set_toast("At last file");
                return;
            }
            sess.selected_file_idx + 1
        } else {
            if sess.selected_file_idx == 0 {
                self.set_toast("At first file");
                return;
            }
            sess.selected_file_idx - 1
        };
        sess.selected_file_idx = next;
        if let Some(hdr) = sess.file_header_row(next) {
            sess.diff_cursor = hdr;
            sess.diff_scroll = hdr;
        }
        self.mark_active_ui_dirty();
    }

    fn toggle_collapse_or_open_diff(&mut self, focus_diff_from_nav: bool) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let Some(file) = sess.snapshot.files.get(sess.selected_file_idx).cloned() else {
            return;
        };
        if sess.focus == ReviewFocus::Navigator && focus_diff_from_nav {
            sess.collapsed_files.remove(&file.path);
            sess.rebuild_rows();
            if let Some(hdr) = sess.file_header_row(sess.selected_file_idx) {
                sess.diff_cursor = hdr;
                sess.diff_scroll = hdr;
            }
            sess.focus = ReviewFocus::Diff;
            self.mark_active_ui_dirty();
            return;
        }
        if !sess.collapsed_files.remove(&file.path) {
            sess.collapsed_files.insert(file.path.clone());
        }
        sess.rebuild_rows();
        if let Some(hdr) = sess.file_header_row(sess.selected_file_idx) {
            sess.diff_cursor = hdr;
            if sess.diff_scroll > hdr {
                sess.diff_scroll = hdr;
            }
        }
        self.mark_active_ui_dirty();
    }

    fn toggle_visual_selection(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        sess.focus = ReviewFocus::Diff;
        if sess.rows.is_empty() {
            return;
        }
        if sess.visual_anchor.take().is_some() {
            self.set_toast("Cleared range selection");
        } else {
            sess.visual_anchor = Some(sess.diff_cursor);
            self.set_toast("Range selection active (move with j/k, press c to comment)");
        }
    }

    fn start_reattach_at_cursor(&mut self) {
        let comment_id = {
            let Some(sess) = self.active_session() else {
                return;
            };
            sess.rows
                .get(sess.diff_cursor)
                .and_then(|row| match &row.kind {
                    DiffRowKind::InlineComment { comment_id } => Some(comment_id.clone()),
                    _ => None,
                })
        };
        if let Some(id) = comment_id {
            self.start_reattach_comment(&id);
        } else {
            self.set_toast(
                "Move cursor onto a stale comment (or press Alt+A in its editor) to reattach.",
            );
        }
    }

    fn discard_comment_at_cursor(&mut self) {
        let target = {
            let Some(sess) = self.active_session() else {
                return;
            };
            sess.rows
                .get(sess.diff_cursor)
                .and_then(|row| match &row.kind {
                    DiffRowKind::InlineComment { comment_id } => {
                        sess.comments.iter().find(|c| &c.id == comment_id).cloned()
                    }
                    _ => None,
                })
        };
        if let Some(comment) = target {
            let _ = self.delete_comment(&comment.id, Some(&comment));
        } else {
            self.set_toast("Move cursor onto a comment row to discard it.");
        }
    }

    fn open_comment_editor(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };

        if sess.focus == ReviewFocus::Diff
            && let Some(row) = sess.rows.get(sess.diff_cursor).cloned()
            && let DiffRowKind::InlineComment { ref comment_id } = row.kind
            && let Some(existing) = sess.comments.iter().find(|c| &c.id == comment_id).cloned()
        {
            let original = existing.clone();
            self.comment_editor = Some(
                ReviewCommentEditor::new(
                    Some(existing.id),
                    existing.path,
                    existing.anchor,
                    existing.target_digest,
                    existing.excerpt,
                    &existing.body,
                )
                .with_stale(existing.stale, existing.stale_reason)
                .with_original_comment(Some(original)),
            );
            return;
        }

        if sess.snapshot.files.is_empty() {
            return;
        }

        if let Some(anchor_idx) = sess.visual_anchor {
            if let Some((path, anchor, excerpt)) =
                resolve_range_anchor(&sess.rows, anchor_idx, sess.diff_cursor)
            {
                let digest = sess
                    .snapshot
                    .files
                    .iter()
                    .find(|f| f.path == path)
                    .and_then(file_version_key);
                self.comment_editor = Some(ReviewCommentEditor::new(
                    None, path, anchor, digest, excerpt, "",
                ));
            }
            return;
        }

        if sess.focus == ReviewFocus::Navigator {
            let Some(file) = sess.snapshot.files.get(sess.selected_file_idx) else {
                return;
            };
            let existing = sess
                .comments
                .iter()
                .find(|c| c.path == file.path && matches!(c.anchor, CommentAnchor::File))
                .cloned();
            self.comment_editor = Some(
                ReviewCommentEditor::new(
                    existing.as_ref().map(|c| c.id.clone()),
                    file.path.clone(),
                    CommentAnchor::File,
                    file_version_key(file),
                    file.path.clone(),
                    existing.as_ref().map(|c| c.body.as_str()).unwrap_or(""),
                )
                .with_stale(
                    existing.as_ref().is_some_and(|c| c.stale),
                    existing.as_ref().and_then(|c| c.stale_reason.clone()),
                )
                .with_original_comment(existing),
            );
            return;
        }

        let Some(row) = sess.rows.get(sess.diff_cursor).cloned() else {
            return;
        };
        let anchor = row.comment_anchor.unwrap_or(CommentAnchor::File);
        let digest = sess
            .snapshot
            .files
            .get(row.file_idx)
            .and_then(file_version_key);
        let existing = sess
            .comments
            .iter()
            .find(|c| c.path == row.path && c.anchor == anchor && !c.stale)
            .cloned();
        self.comment_editor = Some(
            ReviewCommentEditor::new(
                existing.as_ref().map(|c| c.id.clone()),
                row.path,
                anchor,
                digest,
                row.comment_excerpt,
                existing.as_ref().map(|c| c.body.as_str()).unwrap_or(""),
            )
            .with_original_comment(existing),
        );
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

fn inner_of(area: Rect, top_title: bool, right_border: bool) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    Rect::new(
        area.x,
        area.y + u16::from(top_title),
        area.width.saturating_sub(u16::from(right_border)),
        area.height.saturating_sub(u16::from(top_title)),
    )
}
