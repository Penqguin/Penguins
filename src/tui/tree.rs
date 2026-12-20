//! Full-screen searchable and collapsible `/tree` hierarchy view across Projects.
//!
//! Renders Environments/Projects, Threads, Side chats, and subagents with live Attention
//! states and distinct labels (`[Side chat]`, `[Subagent]`, `[Provider subagent]`).
//! Selecting a Side chat returns its parent Thread alongside it so both open together.

use super::thread_search::{
    DescendantSummary, MonitoringSummary, SearchContext, SearchQuery, SidebarSection,
    classify_root, tree_initial_select_rank,
};
use crate::one_line;
use crate::protocol::{AttentionState, SidebarProjectNode, SidebarThreadNode, ThreadMeta};
use crate::theme::{Theme, spinner_frame, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use std::collections::BTreeSet;
use std::time::Instant;

/// Action returned when the user presses `Enter` on a row in `/tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeSelection {
    Thread {
        env_id: String,
        thread_id: String,
    },
    SideChat {
        env_id: String,
        parent_thread_id: String,
        side_chat_id: String,
    },
}

/// Outcome of handling a key event inside [`TreeModal`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeOutcome {
    Continue,
    Close,
    Open(TreeSelection),
}

#[derive(Clone, Debug)]
enum TreeRow {
    Project {
        env_id: String,
        project_id: String,
        title: String,
        count: usize,
        collapsed: bool,
        attention: DescendantSummary,
    },
    Thread {
        env_id: String,
        meta: Box<ThreadMeta>,
        attention: AttentionState,
        has_deferred: bool,
        queued_count: usize,
        bubbled_blocked: bool,
        descendants: DescendantSummary,
        depth: usize,
        has_children: bool,
        expanded: bool,
        direct_match: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TreeRowIdentity {
    Project(String, String),
    Thread(String, String),
}

impl TreeRow {
    fn identity(&self) -> TreeRowIdentity {
        match self {
            Self::Project {
                env_id, project_id, ..
            } => TreeRowIdentity::Project(env_id.clone(), project_id.clone()),
            Self::Thread { env_id, meta, .. } => {
                TreeRowIdentity::Thread(env_id.clone(), meta.thread_id.clone())
            }
        }
    }
}

pub struct TreeModal {
    projects: Vec<SidebarProjectNode>,
    rows: Vec<TreeRow>,
    summary: MonitoringSummary,
    selected: usize,
    scroll_offset: usize,
    collapsed_projects: BTreeSet<String>,
    collapsed_threads: BTreeSet<String>,
    search_active: bool,
    search_query: String,
    pre_search_selection: Option<TreeRowIdentity>,
    started_at: Instant,
}

impl TreeModal {
    pub fn new(projects: Vec<SidebarProjectNode>, focused_thread_id: Option<&str>) -> Self {
        Self::with_filter(projects, focused_thread_id, "")
    }

    pub fn with_filter(
        projects: Vec<SidebarProjectNode>,
        focused_thread_id: Option<&str>,
        initial_filter: &str,
    ) -> Self {
        let mut modal = Self {
            projects,
            rows: Vec::new(),
            summary: MonitoringSummary::default(),
            selected: 0,
            scroll_offset: 0,
            collapsed_projects: BTreeSet::new(),
            collapsed_threads: BTreeSet::new(),
            search_active: false,
            search_query: initial_filter.trim().to_owned(),
            pre_search_selection: None,
            started_at: Instant::now(),
        };
        modal.rebuild_rows();
        modal.selected = modal.initial_selection_index(focused_thread_id);
        modal
    }

    pub fn is_filtering(&self) -> bool {
        !SearchQuery::parse(&self.search_query).is_empty()
    }

    /// Returns triage-derived monitoring counts for the current filtered snapshot (ADR-0014).
    pub fn monitoring_summary(&self) -> MonitoringSummary {
        self.summary.clone()
    }

    /// Selects attention first (`Blocked` > `Failed` > `DoneUnread` > deferred/queued),
    /// then running (`active_run_id` / `Working`), otherwise `focused_thread_id`.
    fn initial_selection_index(&self, focused_thread_id: Option<&str>) -> usize {
        let filtering = self.is_filtering();
        let mut best: Option<(u8, Option<&str>, usize)> = None;
        for (idx, row) in self.rows.iter().enumerate() {
            let TreeRow::Thread {
                meta,
                attention,
                has_deferred,
                queued_count,
                direct_match,
                ..
            } = row
            else {
                continue;
            };
            if filtering && !direct_match {
                continue;
            }
            let temp = SidebarThreadNode {
                meta: (**meta).clone(),
                attention: crate::protocol::ThreadAttention {
                    state: *attention,
                    has_deferred: *has_deferred,
                    deferred_request_ids: Vec::new(),
                    queued_count: *queued_count,
                    bubbled_blocked: false,
                },
                children: Vec::new(),
            };
            let rank = tree_initial_select_rank(&temp);
            if rank >= 5 {
                continue;
            }
            let updated = meta.updated_at.as_deref();
            let replace = match best {
                None => true,
                Some((best_rank, best_updated, _)) => {
                    rank < best_rank || (rank == best_rank && updated > best_updated)
                }
            };
            if replace {
                best = Some((rank, updated, idx));
            }
        }
        if let Some((_, _, idx)) = best {
            return idx;
        }
        if self.is_filtering() {
            if let Some(tid) = focused_thread_id
                && let Some(pos) = self.rows.iter().position(|r| {
                    matches!(r, TreeRow::Thread { meta, direct_match: true, .. } if meta.thread_id == tid)
                })
            {
                return pos;
            }
            if let Some(pos) = self.rows.iter().position(|r| {
                matches!(
                    r,
                    TreeRow::Thread {
                        direct_match: true,
                        ..
                    }
                )
            }) {
                return pos;
            }
        }
        if let Some(tid) = focused_thread_id
            && let Some(pos) = self
                .rows
                .iter()
                .position(|r| matches!(r, TreeRow::Thread { meta, .. } if meta.thread_id == tid))
        {
            return pos;
        }
        if self.is_filtering()
            && let Some(pos) = self
                .rows
                .iter()
                .position(|r| matches!(r, TreeRow::Thread { .. }))
        {
            return pos;
        }
        0
    }

    /// Updates live Attention states and hierarchy without stealing focus or resetting search.
    pub fn update_projects(&mut self, projects: Vec<SidebarProjectNode>) {
        let prev_identity = self.rows.get(self.selected).map(TreeRow::identity);
        self.projects = projects;
        self.rebuild_rows();
        // One past the end leaves no actionable row after a live removal.
        self.selected = prev_identity
            .and_then(|id| self.rows.iter().position(|r| r.identity() == id))
            .unwrap_or(self.rows.len());
    }

    fn clear_search(&mut self) {
        let prev_identity = self.rows.get(self.selected).map(TreeRow::identity);
        let prior = self.pre_search_selection.take();
        let prev_ancestors = prev_identity
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        let prior_ancestors = prior
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        self.search_active = false;
        self.search_query.clear();
        self.rebuild_rows();
        self.restore_selection(
            &[prev_identity, prior],
            &[&prev_ancestors, &prior_ancestors],
        );
    }

    fn restore_selection(
        &mut self,
        preferred: &[Option<TreeRowIdentity>],
        ancestor_chains: &[&[TreeRowIdentity]],
    ) {
        for ident in preferred.iter().flatten() {
            if let Some(pos) = self.rows.iter().position(|r| r.identity() == *ident) {
                self.selected = pos;
                return;
            }
        }
        for chain in ancestor_chains {
            for ident in *chain {
                if let Some(pos) = self.rows.iter().position(|r| r.identity() == *ident) {
                    self.selected = pos;
                    return;
                }
            }
        }
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn ancestor_identities(&self, ident: &TreeRowIdentity) -> Vec<TreeRowIdentity> {
        let TreeRowIdentity::Thread(env_id, thread_id) = ident else {
            return Vec::new();
        };
        for proj in &self.projects {
            if &proj.env_id != env_id {
                continue;
            }
            let mut chain = Vec::new();
            if find_thread_ancestors(&proj.threads, thread_id, &mut chain) {
                let mut out: Vec<TreeRowIdentity> = chain
                    .into_iter()
                    .rev()
                    .map(|tid| TreeRowIdentity::Thread(env_id.clone(), tid))
                    .collect();
                out.push(TreeRowIdentity::Project(env_id.clone(), proj.id.clone()));
                return out;
            }
        }
        Vec::new()
    }

    pub fn rebuild_rows(&mut self) {
        let query = SearchQuery::parse(&self.search_query);
        self.summary = MonitoringSummary::from_projects(&self.projects, &query);
        let filtering = !query.is_empty();
        let mut rows = Vec::new();
        for proj in &self.projects {
            let matching_roots: Vec<(&SidebarThreadNode, SidebarSection)> = proj
                .threads
                .iter()
                .filter_map(|root| {
                    let section = classify_root(root);
                    if !filtering || query.root_matches(root, &proj.env_id, &proj.title, section) {
                        Some((root, section))
                    } else {
                        None
                    }
                })
                .collect();
            if filtering && matching_roots.is_empty() {
                continue;
            }
            let key = format!("{}::{}", proj.env_id, proj.id);
            let collapsed = !filtering && self.collapsed_projects.contains(&key);
            let mut summary = DescendantSummary::default();
            for (root, _) in &matching_roots {
                summary.include_subtree(root);
            }
            rows.push(TreeRow::Project {
                env_id: proj.env_id.clone(),
                project_id: proj.id.clone(),
                title: proj.title.clone(),
                count: matching_roots.len(),
                collapsed,
                attention: summary,
            });
            if !collapsed {
                for (node, section) in matching_roots {
                    self.push_thread(
                        node,
                        &proj.env_id,
                        &proj.title,
                        section,
                        &[],
                        1,
                        &query,
                        filtering,
                        &mut rows,
                    );
                }
            }
        }
        self.rows = rows;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_thread<'a>(
        &self,
        node: &'a SidebarThreadNode,
        env_label: &str,
        project_title: &str,
        root_section: SidebarSection,
        ancestors: &[&'a SidebarThreadNode],
        depth: usize,
        query: &SearchQuery,
        filtering: bool,
        rows: &mut Vec<TreeRow>,
    ) {
        let ctx = SearchContext {
            env_label,
            project_title,
            root_section,
            ancestors,
        };
        let (subtree_match, direct_match) = if filtering {
            let m = query.match_node(node, &ctx);
            if !m.visible {
                return;
            }
            (m, query.node_matches(node, &ctx))
        } else {
            (
                super::thread_search::SubtreeMatch {
                    visible: true,
                    expand_for_descendant: false,
                },
                false,
            )
        };
        let has_children = !node.children.is_empty();
        let expanded = (filtering && subtree_match.expand_for_descendant)
            || !self.collapsed_threads.contains(&node.meta.thread_id);
        rows.push(TreeRow::Thread {
            env_id: node.meta.env_id.clone(),
            meta: Box::new(node.meta.clone()),
            attention: node.attention.state,
            has_deferred: node.attention.has_deferred,
            queued_count: node.attention.queued_count,
            bubbled_blocked: node.attention.bubbled_blocked,
            descendants: DescendantSummary::of_descendants(node),
            depth,
            has_children,
            expanded,
            direct_match,
        });
        if has_children && expanded {
            let mut next_ancestors = Vec::with_capacity(ancestors.len() + 1);
            next_ancestors.extend_from_slice(ancestors);
            next_ancestors.push(node);
            for child in &node.children {
                self.push_thread(
                    child,
                    env_label,
                    project_title,
                    root_section,
                    &next_ancestors,
                    depth + 1,
                    query,
                    filtering,
                    rows,
                );
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TreeOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let has_mod = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if self.search_active {
            return self.handle_search_key(key, ctrl);
        }
        match key.code {
            KeyCode::Char('c') if ctrl && !alt => TreeOutcome::Close,
            KeyCode::Esc | KeyCode::Char('q') if !has_mod => {
                if !self.search_query.is_empty() {
                    self.clear_search();
                    TreeOutcome::Continue
                } else {
                    TreeOutcome::Close
                }
            }
            KeyCode::Char('/') if !has_mod => {
                if !self.is_filtering() {
                    self.pre_search_selection = self.rows.get(self.selected).map(TreeRow::identity);
                }
                self.search_active = true;
                TreeOutcome::Continue
            }
            KeyCode::Up | KeyCode::Char('k') if !has_mod => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                TreeOutcome::Continue
            }
            KeyCode::Down | KeyCode::Char('j') if !has_mod => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
                TreeOutcome::Continue
            }
            KeyCode::Left | KeyCode::Char('h') if !has_mod => {
                self.collapse_selected();
                TreeOutcome::Continue
            }
            KeyCode::Right | KeyCode::Char('l') if !has_mod => {
                self.expand_selected();
                TreeOutcome::Continue
            }
            KeyCode::Enter if !has_mod => self.activate_selected(),
            _ => TreeOutcome::Continue,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> TreeOutcome {
        match mouse.kind {
            MouseEventKind::ScrollUp if self.selected > 0 => {
                self.selected -= 1;
            }
            MouseEventKind::ScrollDown if self.selected + 1 < self.rows.len() => {
                self.selected += 1;
            }
            _ => {}
        }
        TreeOutcome::Continue
    }

    fn handle_search_key(&mut self, key: KeyEvent, ctrl: bool) -> TreeOutcome {
        match key.code {
            KeyCode::Esc => {
                self.clear_search();
                TreeOutcome::Continue
            }
            KeyCode::Enter => {
                self.search_active = false;
                if !self.is_filtering() {
                    self.pre_search_selection = None;
                }
                TreeOutcome::Continue
            }
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                TreeOutcome::Continue
            }
            KeyCode::Down => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
                TreeOutcome::Continue
            }
            KeyCode::Backspace => {
                self.search_query.pop();
                self.rebuild_rows();
                TreeOutcome::Continue
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.search_query.push(c);
                self.rebuild_rows();
                TreeOutcome::Continue
            }
            _ => TreeOutcome::Continue,
        }
    }

    fn collapse_selected(&mut self) {
        if self.is_filtering() {
            return;
        }
        match self.rows.get(self.selected).cloned() {
            Some(TreeRow::Project {
                env_id,
                project_id,
                collapsed: false,
                ..
            }) => {
                self.collapsed_projects
                    .insert(format!("{env_id}::{project_id}"));
                self.rebuild_rows();
            }
            Some(TreeRow::Thread {
                meta,
                has_children: true,
                expanded: true,
                ..
            }) => {
                self.collapsed_threads.insert(meta.thread_id);
                self.rebuild_rows();
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self) {
        if self.is_filtering() {
            return;
        }
        match self.rows.get(self.selected).cloned() {
            Some(TreeRow::Project {
                env_id,
                project_id,
                collapsed: true,
                ..
            }) => {
                self.collapsed_projects
                    .remove(&format!("{env_id}::{project_id}"));
                self.rebuild_rows();
            }
            Some(TreeRow::Thread {
                meta,
                has_children: true,
                expanded: false,
                ..
            }) => {
                self.collapsed_threads.remove(&meta.thread_id);
                self.rebuild_rows();
            }
            _ => {}
        }
    }

    fn activate_selected(&mut self) -> TreeOutcome {
        match self.rows.get(self.selected).cloned() {
            Some(TreeRow::Project {
                env_id,
                project_id,
                collapsed,
                ..
            }) => {
                if self.is_filtering() {
                    return TreeOutcome::Continue;
                }
                let key = format!("{env_id}::{project_id}");
                if collapsed {
                    self.collapsed_projects.remove(&key);
                } else {
                    self.collapsed_projects.insert(key);
                }
                self.rebuild_rows();
                TreeOutcome::Continue
            }
            Some(TreeRow::Thread { env_id, meta, .. }) => {
                if meta.is_side_chat()
                    && let Some(parent_id) = meta.effective_parent_id()
                {
                    TreeOutcome::Open(TreeSelection::SideChat {
                        env_id,
                        parent_thread_id: parent_id.to_owned(),
                        side_chat_id: meta.thread_id,
                    })
                } else {
                    TreeOutcome::Open(TreeSelection::Thread {
                        env_id,
                        thread_id: if meta.is_subagent() {
                            meta.effective_parent_id()
                                .unwrap_or(&meta.thread_id)
                                .to_owned()
                        } else {
                            meta.thread_id
                        },
                    })
                }
            }
            None => TreeOutcome::Continue,
        }
    }

    pub fn render(&mut self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        if area.width < 12 || area.height < 6 {
            return;
        }
        frame.render_widget(Clear, area);
        let summary = self.monitoring_summary().format_compact();
        let title = format!(" Thread Tree (/tree) · {summary} ");
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.accent())
            .title(Span::styled(title, theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [search_area, list_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        let search_prefix = if self.search_active {
            "/ "
        } else {
            "Search (/): "
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(search_prefix, theme.accent_bold()),
                Span::raw(one_line(&self.search_query)),
            ])),
            search_area,
        );

        let view_h = list_area.height as usize;
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if view_h > 0 && self.selected >= self.scroll_offset + view_h {
            self.scroll_offset = self.selected + 1 - view_h;
        }

        let width = list_area.width as usize;
        let elapsed = self.started_at.elapsed().as_millis();
        let trimmed = self.search_query.trim();
        let lines: Vec<Line<'static>> = if self.rows.is_empty() {
            let msg = if !trimmed.is_empty() {
                format!("  No matches for \"{}\"", one_line(trimmed))
            } else {
                "  No projects or threads".to_owned()
            };
            vec![Line::styled(truncate_to_width(&msg, width), theme.dim())]
        } else {
            self.rows
                .iter()
                .enumerate()
                .skip(self.scroll_offset)
                .take(view_h)
                .map(|(idx, row)| render_tree_row(row, idx == self.selected, width, elapsed, theme))
                .collect()
        };
        frame.render_widget(Paragraph::new(lines), list_area);

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓/jk move · ←→/hl fold · / search · Enter open (Side chat opens beside parent) · Esc close",
                width,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

fn find_thread_ancestors(
    nodes: &[SidebarThreadNode],
    target_id: &str,
    ancestors: &mut Vec<String>,
) -> bool {
    for node in nodes {
        if node.meta.thread_id == target_id {
            return true;
        }
        ancestors.push(node.meta.thread_id.clone());
        if find_thread_ancestors(&node.children, target_id, ancestors) {
            return true;
        }
        ancestors.pop();
    }
    false
}

fn render_tree_row(
    row: &TreeRow,
    selected: bool,
    width: usize,
    elapsed_ms: u128,
    theme: Theme,
) -> Line<'static> {
    match row {
        TreeRow::Project {
            title,
            count,
            collapsed,
            attention,
            ..
        } => {
            let chevron = if *collapsed { "▸" } else { "▾" };
            let mut badges = String::new();
            if *collapsed {
                if attention.blocked {
                    badges.push_str(" !");
                }
                if attention.failed {
                    badges.push_str(" ✖");
                }
                if attention.working {
                    badges.push(' ');
                    badges.push_str(spinner_frame(elapsed_ms));
                }
                if attention.unread {
                    badges.push_str(" ●");
                }
                if attention.deferred {
                    badges.push_str(" (def)");
                }
                if attention.queued > 0 {
                    badges.push_str(&format!(" +{}", attention.queued));
                }
            }
            let text = format!("{chevron} {} ({count}){badges}", one_line(title));
            Line::styled(
                truncate_to_width(&text, width),
                if selected {
                    theme.selected()
                } else {
                    theme.bold()
                },
            )
        }
        TreeRow::Thread {
            meta,
            attention,
            has_deferred,
            queued_count,
            bubbled_blocked,
            descendants,
            depth,
            has_children,
            expanded,
            ..
        } => {
            let indent = "  ".repeat(*depth);
            let branch = if *has_children {
                if *expanded { "▾ " } else { "▸ " }
            } else if *depth > 1 {
                "└ "
            } else {
                "  "
            };
            let (badge, badge_style) = match attention {
                AttentionState::Blocked => ("!", theme.warning_bold()),
                AttentionState::Failed => ("✖", theme.error()),
                AttentionState::Working => (spinner_frame(elapsed_ms), theme.accent()),
                AttentionState::DoneUnread => ("●", theme.success()),
                AttentionState::Idle => ("·", theme.dim()),
            };
            let kind_tag = if meta.is_side_chat() {
                " [Side chat]"
            } else if meta.is_provider_subagent() {
                " [Provider subagent]"
            } else if meta.is_subagent() {
                " [Subagent]"
            } else if meta.lineage.workflow_step {
                " [Workflow]"
            } else {
                ""
            };
            let kind_style = if meta.is_side_chat() {
                theme.accent_bold()
            } else if meta.is_subagent() {
                theme.warning()
            } else {
                theme.dim()
            };
            let show_desc = *has_children && !*expanded;
            let mut suffix = String::new();
            if show_desc && (*bubbled_blocked || descendants.blocked) {
                suffix.push_str(" ▲");
            }
            if show_desc && descendants.failed && *attention != AttentionState::Failed {
                suffix.push_str(" ✖");
            }
            if show_desc && descendants.working && *attention != AttentionState::Working {
                suffix.push(' ');
                suffix.push_str(spinner_frame(elapsed_ms));
            }
            if show_desc && descendants.unread && *attention != AttentionState::DoneUnread {
                suffix.push_str(" ●");
            }
            if *has_deferred || (show_desc && descendants.deferred) {
                suffix.push_str(" (def)");
            }
            let total_queued = *queued_count + if show_desc { descendants.queued } else { 0 };
            if total_queued > 0 {
                suffix.push_str(&format!(" +{total_queued}"));
            }
            let title = one_line(&meta.title);
            if selected {
                let full = format!("{indent}{branch}{badge} {title}{kind_tag}{suffix}");
                Line::styled(truncate_to_width(&full, width), theme.selected())
            } else {
                let mut spans = vec![
                    Span::raw(format!("{indent}{branch}")),
                    Span::styled(format!("{badge} "), badge_style),
                    Span::raw(truncate_to_width(
                        &title,
                        width
                            .saturating_sub(
                                indent.len()
                                    + branch.chars().count()
                                    + kind_tag.len()
                                    + suffix.chars().count()
                                    + 3,
                            )
                            .max(8),
                    )),
                ];
                if !kind_tag.is_empty() {
                    spans.push(Span::styled(kind_tag.to_owned(), kind_style));
                }
                if !suffix.is_empty() {
                    spans.push(Span::styled(suffix, theme.dim()));
                }
                Line::from(spans)
            }
        }
    }
}
