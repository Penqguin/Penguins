//! Right Side chat sidebar state, sibling switcher, welcome/draft handling, and rendering.
//!
//! Keeps the parent Thread visible beside one selected Side chat with an independent
//! Composer, Transcript, activity list, scroll position, and Draft. On narrow terminals
//! renders as a temporary overlay drawer without overwriting the user's preferred width
//! or open state. Incoming events never take keyboard focus.

use crate::files::FileIndex;
use crate::markdown;
use crate::models::format_model_selection;
use crate::protocol::{
    ActivityEntryKind, AttentionState, ModelCatalogEntry, ModelSelection, SidebarProjectNode,
    SidebarThreadNode, ThreadSnapshotData, WorkspaceTarget,
};
use crate::skills::SkillIndex;
use crate::state::WorkspaceState;
use crate::theme::{Theme, spinner_frame, truncate_to_width, wrap_styled_line};
use crate::tui::composer::{ComposerState, NewThreadOptions};
use crate::tui::modals::PendingRequestCard;
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

/// Summary of unread/attention indicators for a parent's Side chats (visible even when collapsed).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SideChatBadge {
    pub count: usize,
    pub blocked: bool,
    pub failed: bool,
    pub working: bool,
    pub unread: bool,
}

impl SideChatBadge {
    pub fn compact_label(&self) -> Option<String> {
        if self.count == 0 {
            return None;
        }
        let indicator = if self.blocked {
            "!"
        } else if self.failed {
            "✖"
        } else if self.working {
            "*"
        } else if self.unread {
            "●"
        } else {
            ""
        };
        if indicator.is_empty() {
            Some(format!("Side {}", self.count))
        } else {
            Some(format!("Side {} {indicator}", self.count))
        }
    }
}

pub struct SideChatState {
    pub open: bool,
    pub preferred_width: u16,
    pub focused: bool,
    pub new_mode: bool,
    pub selected_id: Option<String>,
    pub siblings: Vec<SidebarThreadNode>,
    pub snapshot: Option<ThreadSnapshotData>,
    pub composer: ComposerState,
    pub scroll_from_bottom: usize,
    pub has_new_messages: bool,
    pub expanded_activity: BTreeSet<String>,
    pub unread_ids: BTreeSet<String>,
    pub request_card: Option<PendingRequestCard>,
    pub overlay_dismissed: bool,
    pub total_wrapped_lines: usize,
    pub viewport_height: usize,
    pub area: Rect,
    pub transcript_area: Rect,
    pub composer_area: Rect,
    pub tab_hitboxes: Vec<(Rect, Option<String>)>,
    pub activity_hitboxes: Vec<(Rect, String)>,
    pub pending_target_by_parent: HashMap<(String, String), String>,

    last_message_sig: HashMap<String, (usize, usize)>,
    started_at: Instant,
}

impl SideChatState {
    pub fn new(default_width: u16) -> Self {
        Self {
            open: false,
            preferred_width: default_width.max(30),
            focused: false,
            new_mode: false,
            selected_id: None,
            siblings: Vec::new(),
            snapshot: None,
            composer: ComposerState::new(),
            scroll_from_bottom: 0,
            has_new_messages: false,
            expanded_activity: BTreeSet::new(),
            unread_ids: BTreeSet::new(),
            request_card: None,
            overlay_dismissed: false,
            total_wrapped_lines: 0,
            viewport_height: 1,
            area: Rect::default(),
            transcript_area: Rect::default(),
            composer_area: Rect::default(),
            tab_hitboxes: Vec::new(),
            activity_hitboxes: Vec::new(),
            pending_target_by_parent: HashMap::new(),
            last_message_sig: HashMap::new(),
            started_at: Instant::now(),
        }
    }

    pub fn is_overlay(&self, total_width: u16, narrow_cols: u16) -> bool {
        total_width < narrow_cols
    }

    /// Computes live attention/unread indicators across all sibling Side chats, even when collapsed.
    pub fn badge(&self) -> SideChatBadge {
        let mut badge = SideChatBadge {
            count: self.siblings.len(),
            ..SideChatBadge::default()
        };
        for node in &self.siblings {
            match node.attention.state {
                AttentionState::Blocked => badge.blocked = true,
                AttentionState::Failed => badge.failed = true,
                AttentionState::Working => badge.working = true,
                AttentionState::DoneUnread => badge.unread = true,
                AttentionState::Idle => {}
            }
            if node.attention.bubbled_blocked {
                badge.blocked = true;
            }
            if self.unread_ids.contains(&node.meta.thread_id) {
                badge.unread = true;
            }
        }
        badge
    }

    /// Collects all native Side chats whose effective parent is `parent_thread_id`.
    /// Clears stale unread indicators when a sibling leaves `DoneUnread` or disappears.
    /// Never takes keyboard focus.
    pub fn sync_siblings(
        &mut self,
        projects: &[SidebarProjectNode],
        env_id: &str,
        parent_thread_id: Option<&str>,
    ) {
        let Some(parent_id) = parent_thread_id else {
            self.siblings.clear();
            self.unread_ids.clear();
            return;
        };
        let mut found = Vec::new();
        for proj in projects {
            if proj.env_id == env_id {
                collect_side_chats(&proj.threads, parent_id, &mut found);
            }
        }
        found.sort_by(|a, b| a.meta.updated_at.cmp(&b.meta.updated_at));
        let found_ids: BTreeSet<&str> = found.iter().map(|n| n.meta.thread_id.as_str()).collect();
        self.unread_ids.retain(|id| found_ids.contains(id.as_str()));
        for node in &found {
            let tid = &node.meta.thread_id;
            if node.attention.state == AttentionState::DoneUnread {
                if !(self.open && self.focused && self.selected_id.as_deref() == Some(tid.as_str()))
                {
                    self.unread_ids.insert(tid.clone());
                }
            } else {
                self.unread_ids.remove(tid);
            }
        }
        self.siblings = found;
    }

    /// Clears the persisted draft for an existing Side chat (always marking dirty).
    pub fn clear_draft(&mut self, env_id: &str, side_chat_id: &str, state: &mut WorkspaceState) {
        let key = WorkspaceState::draft_thread_key(env_id, side_chat_id);
        state.clear_draft(key);
    }

    /// Clears any in-memory or persisted pending side-chat fork target matching `(env_id, thread_id)`.
    pub fn clear_matching_pending_targets(
        &mut self,
        env_id: &str,
        thread_id: &str,
        state: &mut WorkspaceState,
    ) -> bool {
        let mut cleared = false;
        let mut parents: std::collections::BTreeSet<String> = self
            .pending_target_by_parent
            .iter()
            .filter(|((e, _), target)| e == env_id && target.as_str() == thread_id)
            .map(|((_, p), _)| p.clone())
            .collect();
        let prefix = format!("{env_id}::");
        for (k, target) in &state.pending_side_chat_targets {
            if target == thread_id
                && let Some(p) = k.strip_prefix(&prefix)
            {
                parents.insert(p.to_owned());
            }
        }
        for p in parents {
            self.pending_target_by_parent
                .remove(&(env_id.to_owned(), p.clone()));
            if matches!(
                state.cas_side_target(crate::state::SideTargetCas {
                    env_id,
                    parent_thread_id: &p,
                    expected: Some(thread_id),
                    next: None,
                }),
                Ok(true)
            ) {
                cleared = true;
            }
        }
        cleared
    }

    /// Clears the persisted draft for a parent's New Side chat welcome screen (always marking dirty).
    pub fn clear_new_draft(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        state: &mut WorkspaceState,
    ) {
        let key = WorkspaceState::draft_new_side_key(env_id, parent_thread_id);
        state.clear_draft(key);
    }

    /// Toggles expansion of an activity item at terminal coordinates `(col, row)`.
    pub fn toggle_activity_at(&mut self, col: u16, row: u16) -> bool {
        for (rect, act_id) in &self.activity_hitboxes {
            if col >= rect.x
                && col < rect.x.saturating_add(rect.width)
                && row >= rect.y
                && row < rect.y.saturating_add(rect.height)
            {
                let id = act_id.clone();
                if !self.expanded_activity.remove(&id) {
                    self.expanded_activity.insert(id);
                }
                return true;
            }
        }
        false
    }

    /// Saves current Side chat layout/selection/scroll preferences (and draft ONLY when `include_draft` is true).
    pub fn persist_current(
        &mut self,
        env_id: &str,
        parent_thread_id: Option<&str>,
        state: &mut WorkspaceState,
        include_draft: bool,
    ) {
        let Some(parent_id) = parent_thread_id else {
            return;
        };
        if include_draft {
            let draft_text = self.composer.draft_for_target();
            if self.new_mode || self.selected_id.is_none() {
                let key = WorkspaceState::draft_new_side_key(env_id, parent_id);
                state.set_draft(key, &draft_text);
            } else if let Some(sid) = &self.selected_id {
                let key = WorkspaceState::draft_thread_key(env_id, sid);
                state.set_draft(key, &draft_text);
            }
        }
        if !self.new_mode
            && let Some(sid) = &self.selected_id
        {
            state.set_side_scroll(env_id, parent_id, sid, self.scroll_from_bottom);
        }
        let selected = if self.new_mode {
            None
        } else {
            self.selected_id.clone()
        };
        state.set_thread_side_prefs(
            env_id,
            parent_id,
            self.open,
            self.preferred_width,
            selected,
            self.new_mode,
        );
    }

    /// Restores per-parent Side chat visibility, preferred width, selection, pending fork target, and scroll state.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_for_parent(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        parent_snapshot: Option<&ThreadSnapshotData>,
        fallback_model: Option<ModelSelection>,
        state: &WorkspaceState,
        scope: Option<&str>,
        default_width: u16,
    ) {
        let prefs = state.get_thread_prefs(env_id, parent_thread_id);
        let last_ws_match = scope
            .and_then(|s| state.last_workspace_for_scope(s))
            .filter(|lw| lw.env_id == env_id && lw.thread_id.as_deref() == Some(parent_thread_id));
        self.open = prefs
            .map(|p| p.side_open)
            .or_else(|| last_ws_match.map(|lw| lw.side_open))
            .unwrap_or(false);
        self.preferred_width = prefs.map(|p| p.side_width).unwrap_or(default_width).max(30);

        let target_key = (env_id.to_owned(), parent_thread_id.to_owned());
        if let Some(pending_target) = state.get_pending_side_chat_target(env_id, parent_thread_id) {
            self.pending_target_by_parent
                .insert(target_key, pending_target.to_owned());
            self.enter_new_side_chat(
                env_id,
                parent_thread_id,
                parent_snapshot,
                fallback_model,
                state,
            );
            return;
        }
        self.pending_target_by_parent.remove(&target_key);

        let explicit_new = prefs
            .is_some_and(|p| p.side_new_mode || (p.side_open && p.selected_side_chat_id.is_none()))
            || (prefs.is_none()
                && last_ws_match
                    .is_some_and(|lw| lw.side_open && lw.selected_side_chat_id.is_none()));
        if explicit_new {
            self.enter_new_side_chat(
                env_id,
                parent_thread_id,
                parent_snapshot,
                fallback_model,
                state,
            );
            return;
        }

        let wanted_side = prefs
            .and_then(|p| p.selected_side_chat_id.clone())
            .filter(|sid| self.siblings.iter().any(|n| n.meta.thread_id == *sid))
            .or_else(|| self.siblings.last().map(|n| n.meta.thread_id.clone()));

        if let Some(sid) = wanted_side {
            self.select_existing(env_id, parent_thread_id, &sid, state);
        } else {
            self.enter_new_side_chat(
                env_id,
                parent_thread_id,
                parent_snapshot,
                fallback_model,
                state,
            );
        }
    }

    /// Prepares the New Side chat welcome screen inheriting the saved parent's settings.
    pub fn enter_new_side_chat(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        parent_snapshot: Option<&ThreadSnapshotData>,
        fallback_model: Option<ModelSelection>,
        state: &WorkspaceState,
    ) {
        self.new_mode = true;
        self.selected_id = None;
        self.snapshot = None;
        self.request_card = None;
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        self.expanded_activity.clear();

        let key = WorkspaceState::draft_new_side_key(env_id, parent_thread_id);
        let draft = state.get_draft(&key).to_owned();

        let options = build_inherited_options(parent_snapshot, fallback_model);
        self.composer.reset_for_target(&draft);
        self.composer.enter_new_thread_mode(options);
    }

    /// Selects an existing saved Side chat and restores its Draft and scroll position from `state`.
    pub fn select_existing(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        side_chat_id: &str,
        state: &WorkspaceState,
    ) {
        self.new_mode = false;
        self.selected_id = Some(side_chat_id.to_owned());
        self.snapshot = None;
        self.request_card = None;
        self.has_new_messages = false;
        self.expanded_activity.clear();
        self.unread_ids.remove(side_chat_id);
        self.scroll_from_bottom = state
            .get_thread_prefs(env_id, parent_thread_id)
            .and_then(|p| p.side_scroll_by_id.get(side_chat_id).copied())
            .unwrap_or(0);

        let key = WorkspaceState::draft_thread_key(env_id, side_chat_id);
        let draft = state.get_draft(&key).to_owned();
        self.composer.reset_for_target(&draft);
        self.composer.exit_new_thread_mode();
    }

    /// Applies an incoming snapshot for a Side chat WITHOUT taking keyboard focus.
    pub fn apply_snapshot(&mut self, snap: ThreadSnapshotData) {
        let tid = snap.meta.thread_id.clone();
        let new_sig = (
            snap.messages.len(),
            snap.messages.last().map_or(0, |m| m.text.len()),
        );
        let prev_sig = self.last_message_sig.insert(tid.clone(), new_sig);
        let is_selected = self.selected_id.as_deref() == Some(tid.as_str());
        if let Some(prev) = prev_sig
            && prev != new_sig
        {
            if is_selected && self.open && self.scroll_from_bottom > 0 {
                self.has_new_messages = true;
            }
            if !self.open || !self.focused || !is_selected {
                self.unread_ids.insert(tid);
            }
        }
        if is_selected {
            if snap.attention.state == AttentionState::DoneUnread && (!self.open || !self.focused) {
                self.unread_ids.insert(snap.meta.thread_id.clone());
            }
            if let Some(card) = &self.request_card
                && !snap
                    .pending_requests
                    .iter()
                    .any(|r| r.id() == card.request_id())
            {
                self.request_card = None;
            }
            self.snapshot = Some(snap);
        }
    }

    pub fn cycle_sibling(&mut self, delta: isize) -> Option<Option<String>> {
        // Slots are existing siblings followed by `+ New`.
        let total = self.siblings.len() + 1;
        let current = if self.new_mode || self.selected_id.is_none() {
            self.siblings.len()
        } else {
            self.selected_id
                .as_deref()
                .and_then(|id| self.siblings.iter().position(|n| n.meta.thread_id == id))
                .unwrap_or(self.siblings.len())
        };
        let next = (current as isize + delta).rem_euclid(total as isize) as usize;
        if next < self.siblings.len() {
            Some(Some(self.siblings[next].meta.thread_id.clone()))
        } else {
            Some(None)
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let max_scroll = self
            .total_wrapped_lines
            .saturating_sub(self.viewport_height);
        self.scroll_from_bottom = (self.scroll_from_bottom + lines).min(max_scroll);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        if self.scroll_from_bottom == 0 {
            self.has_new_messages = false;
            if let Some(sid) = &self.selected_id {
                self.unread_ids.remove(sid);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        overlay: bool,
        parent_title: &str,
        project_root: &str,
        models: &[ModelCatalogEntry],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) {
        self.area = area;
        self.tab_hitboxes.clear();
        if area.width < 12 || area.height < 6 {
            return;
        }
        if overlay {
            frame.render_widget(Clear, area);
        }

        let border_style = if self.focused {
            theme.accent()
        } else {
            theme.border()
        };
        let title_label = if overlay {
            " Side Chat (overlay) "
        } else {
            " Side Chat "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(Span::styled(
                title_label,
                if self.focused {
                    theme.accent_bold()
                } else {
                    theme.dim()
                },
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 4 || inner.width < 8 {
            return;
        }

        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        let request_h = self
            .request_card
            .as_ref()
            .map_or(0, |c| c.desired_height(inner.width, inner.height / 2));
        let composer_h = self
            .composer
            .desired_height(inner.width, true, project_root, queued, files, skills)
            .min(inner.height.saturating_sub(3 + request_h).max(4));
        let [
            switcher_area,
            header_area,
            transcript_area,
            request_area,
            composer_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(request_h),
            Constraint::Length(composer_h),
        ])
        .areas(inner);

        self.transcript_area = transcript_area;
        self.composer_area = composer_area;
        self.viewport_height = transcript_area.height as usize;

        self.render_switcher(switcher_area, frame, theme);
        self.render_sub_header(header_area, frame, theme, parent_title, models);
        self.render_body(transcript_area, frame, theme, parent_title, models);

        if request_h > 0
            && let Some(card) = &self.request_card
        {
            card.render(request_area, frame, theme);
        }

        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        self.composer.render(
            composer_area,
            frame,
            theme,
            self.focused,
            true,
            queued,
            models,
            files,
            skills,
        );
    }

    fn render_switcher(&mut self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let mut x = area.x;
        let max_x = area.x + area.width;
        let elapsed = self.started_at.elapsed().as_millis();
        let mut spans = Vec::new();
        for (idx, node) in self.siblings.iter().enumerate() {
            if x >= max_x {
                break;
            }
            let active =
                !self.new_mode && self.selected_id.as_deref() == Some(&node.meta.thread_id);
            let badge = match node.attention.state {
                AttentionState::Blocked => "!",
                AttentionState::Failed => "✖",
                AttentionState::Working => spinner_frame(elapsed),
                AttentionState::DoneUnread => "●",
                AttentionState::Idle if self.unread_ids.contains(&node.meta.thread_id) => "●",
                AttentionState::Idle => "",
            };
            let title = truncate_to_width(&one_line(&node.meta.title), 12);
            let label = if badge.is_empty() {
                format!(" {}:{title} ", idx + 1)
            } else {
                format!(" {}:{title} {badge} ", idx + 1)
            };
            let w = label.chars().count() as u16;
            let rect = Rect::new(x, area.y, w.min(max_x.saturating_sub(x)), 1);
            self.tab_hitboxes
                .push((rect, Some(node.meta.thread_id.clone())));
            let style = if active {
                theme.selected()
            } else if node.attention.state == AttentionState::Blocked {
                theme.warning_bold()
            } else if self.unread_ids.contains(&node.meta.thread_id) {
                theme.success()
            } else {
                theme.dim()
            };
            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));
            x = x.saturating_add(w).saturating_add(1);
        }

        if x < max_x {
            let label = " + New ";
            let w = label.chars().count() as u16;
            let rect = Rect::new(x, area.y, w.min(max_x.saturating_sub(x)), 1);
            self.tab_hitboxes.push((rect, None));
            let style = if self.new_mode || self.selected_id.is_none() {
                theme.accent_bold()
            } else {
                theme.dim()
            };
            spans.push(Span::styled(label, style));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_sub_header(
        &self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        parent_title: &str,
        models: &[ModelCatalogEntry],
    ) {
        let text = if let Some(snap) = &self.snapshot {
            let model = snap
                .meta
                .model
                .as_ref()
                .map(|m| one_line(&format_model_selection(m, models)))
                .unwrap_or_else(|| "default".into());
            format!(
                "[{}] {} · {}",
                snap.attention.state.label(),
                one_line(&snap.meta.title),
                model
            )
        } else {
            format!("New Side chat for {}", one_line(parent_title))
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(&text, area.width as usize)).style(theme.dim()),
            area,
        );
    }

    fn render_body(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        parent_title: &str,
        models: &[ModelCatalogEntry],
    ) {
        self.activity_hitboxes.clear();
        let width = area.width.max(8) as usize;
        let mut tagged_lines: Vec<(Option<String>, Line<'static>)> = Vec::new();
        if let Some(snap) = &self.snapshot {
            for msg in &snap.messages {
                let clean = terminal_text(&msg.text);
                match msg.role.as_str() {
                    "user" => {
                        tagged_lines.push((None, Line::raw("")));
                        for (idx, row) in clean.split('\n').enumerate() {
                            let prefix = if idx == 0 { "› " } else { "  " };
                            tagged_lines.push((
                                None,
                                Line::from(vec![
                                    Span::styled(prefix, theme.accent_bold()),
                                    Span::styled(row.to_owned(), theme.bold()),
                                ]),
                            ));
                        }
                    }
                    "assistant" => {
                        tagged_lines.push((None, Line::raw("")));
                        for line in markdown::render_markdown(
                            &clean,
                            theme,
                            Span::styled("• ", theme.bold()),
                            "  ",
                        ) {
                            tagged_lines.push((None, line));
                        }
                        if msg.streaming {
                            tagged_lines.push((None, Line::styled("  …streaming", theme.dim())));
                        }
                    }
                    _ => {
                        tagged_lines.push((
                            None,
                            Line::styled(format!("  {}", one_line(&clean)), theme.dim()),
                        ));
                    }
                }
            }
            for act in &snap.activity {
                let expanded = self.expanded_activity.contains(&act.id);
                let chevron = if expanded { "▾" } else { "▸" };
                let (summary, details): (String, Vec<String>) = match &act.kind {
                    ActivityEntryKind::Command {
                        command,
                        output_preview,
                        ..
                    } => (
                        format!("  {chevron} Ran {}", one_line(command)),
                        output_preview
                            .as_deref()
                            .map(|o| {
                                terminal_text(o)
                                    .lines()
                                    .take(8)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    ),
                    ActivityEntryKind::FileChange { verb, paths } => (
                        format!("  {chevron} {} ({} files)", one_line(verb), paths.len()),
                        paths.iter().map(|p| one_line(p)).collect(),
                    ),
                    ActivityEntryKind::Tool { name, summary } => (
                        format!("  {chevron} Tool {}", one_line(name)),
                        summary
                            .as_deref()
                            .map(|s| {
                                terminal_text(s)
                                    .lines()
                                    .take(8)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    ),
                    ActivityEntryKind::Subagent {
                        title, progress, ..
                    } => (
                        format!("  {chevron} Subagent {}", one_line(title)),
                        progress
                            .as_deref()
                            .map(|p| vec![one_line(p)])
                            .unwrap_or_default(),
                    ),
                    ActivityEntryKind::WebSearch { query } => (
                        format!("  {chevron} Searched {}", one_line(query)),
                        Vec::new(),
                    ),
                    ActivityEntryKind::Reasoning { text } => (
                        format!("  {chevron} Reasoning"),
                        terminal_text(text)
                            .lines()
                            .take(8)
                            .map(str::to_owned)
                            .collect(),
                    ),
                    ActivityEntryKind::Error { message } => (
                        format!("  ■ {}", one_line(message)),
                        vec![terminal_text(message)],
                    ),
                };
                let act_id = Some(act.id.clone());
                tagged_lines.push((
                    act_id.clone(),
                    Line::styled(truncate_to_width(&summary, width), theme.dim()),
                ));
                if expanded {
                    for detail in details {
                        tagged_lines.push((
                            act_id.clone(),
                            Line::styled(
                                truncate_to_width(&format!("    │ {detail}"), width),
                                theme.dim(),
                            ),
                        ));
                    }
                }
            }
            if tagged_lines.is_empty() {
                tagged_lines.push((
                    None,
                    Line::styled("  Side chat ready. Type a follow-up below.", theme.dim()),
                ));
            }
        } else {
            let opts = &self.composer.new_options;
            let model = opts
                .model
                .as_ref()
                .map(|m| one_line(&format_model_selection(m, models)))
                .unwrap_or_else(|| "default".into());
            let branch = opts
                .branch
                .as_deref()
                .filter(|b| !b.is_empty())
                .unwrap_or("inherited");
            let worktree = match &opts.workspace {
                WorkspaceTarget::CurrentCheckout => "checkout".to_owned(),
                WorkspaceTarget::NewWorktree { base_ref, .. } => format!("worktree ({base_ref})"),
            };
            for line in [
                Line::raw(""),
                Line::styled("  New Side chat", theme.accent_bold()),
                Line::from(vec![
                    Span::styled("  Parent: ", theme.dim()),
                    Span::styled(one_line(parent_title), theme.bold()),
                ]),
                Line::styled(format!("  Inherited: {branch} · {worktree}"), theme.dim()),
                Line::styled(format!("  Model: {model} (independent)"), theme.dim()),
                Line::styled("  First send creates a native T3 Side chat.", theme.dim()),
            ] {
                tagged_lines.push((None, line));
            }
        }

        let mut wrapped: Vec<(Option<String>, Line<'static>)> = Vec::new();
        for (act_id, line) in &tagged_lines {
            for wline in wrap_styled_line(line, width.saturating_sub(1).max(4), &[]) {
                wrapped.push((act_id.clone(), wline));
            }
        }
        self.total_wrapped_lines = wrapped.len();
        let view_h = area.height as usize;
        let max_scroll = wrapped.len().saturating_sub(view_h);
        if self.scroll_from_bottom > max_scroll {
            self.scroll_from_bottom = max_scroll;
        }
        let end = wrapped.len().saturating_sub(self.scroll_from_bottom);
        let start = end.saturating_sub(view_h);
        let mut visible = Vec::with_capacity(end.saturating_sub(start));
        for (row_offset, (act_id, line)) in wrapped[start..end].iter().enumerate() {
            if let Some(id) = act_id {
                let rect = Rect::new(area.x, area.y + row_offset as u16, area.width, 1);
                self.activity_hitboxes.push((rect, id.clone()));
            }
            visible.push(line.clone());
        }
        frame.render_widget(Paragraph::new(visible), area);

        if self.scroll_from_bottom > 0 && self.has_new_messages {
            let badge = " ↓ New ";
            let bw = badge.chars().count() as u16;
            if area.width >= bw {
                let rect = Rect::new(area.x + area.width - bw, area.y + area.height - 1, bw, 1);
                frame.render_widget(Clear, rect);
                frame.render_widget(Paragraph::new(Line::styled(badge, theme.selected())), rect);
            }
        }
    }
}

fn build_inherited_options(
    parent_snapshot: Option<&ThreadSnapshotData>,
    fallback_model: Option<ModelSelection>,
) -> NewThreadOptions {
    if let Some(parent) = parent_snapshot {
        let workspace = match &parent.meta.worktree_path {
            Some(path) if !path.is_empty() && path != &parent.project_root => {
                WorkspaceTarget::NewWorktree {
                    base_ref: parent.meta.branch.clone().unwrap_or_else(|| path.clone()),
                    branch_name: parent.meta.branch.clone(),
                }
            }
            _ => WorkspaceTarget::CurrentCheckout,
        };
        NewThreadOptions {
            workspace,
            branch: parent.meta.branch.clone(),
            project_label: Some(one_line(&parent.meta.title)),
            is_side_chat: true,
            model: parent.meta.model.clone().or(fallback_model),
            runtime_mode: parent.meta.runtime_mode,
            interaction_mode: parent.meta.interaction_mode,
        }
    } else {
        NewThreadOptions {
            is_side_chat: true,
            model: fallback_model,
            ..NewThreadOptions::default()
        }
    }
}

fn collect_side_chats(
    nodes: &[SidebarThreadNode],
    parent_id: &str,
    out: &mut Vec<SidebarThreadNode>,
) {
    for node in nodes {
        if node.meta.is_side_chat() && node.meta.effective_parent_id() == Some(parent_id) {
            out.push(node.clone());
        }
        collect_side_chats(&node.children, parent_id, out);
    }
}
