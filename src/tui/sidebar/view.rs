use super::{Sidebar, SidebarRow};
use crate::protocol::{
    AttentionState, EnvironmentKind, SidebarProjectNode, SidebarThreadNode, WorkflowSummary,
};
use crate::theme::{spinner_frame, truncate_to_width};
use crate::tui::thread_search::{
    DescendantSummary, SearchContext, SearchQuery, SidebarSection, classify_root,
    subtree_attention_rank, subtree_latest_activity,
};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use std::collections::BTreeSet;

/// Number of leading space columns before a thread's tree glyph / chevron.
/// Shared between rendering and mouse chevron hit-testing so they cannot drift.
pub(super) fn thread_indent_cols(section: SidebarSection, depth: usize) -> usize {
    match section {
        SidebarSection::Running => (depth + 2) * 2,
        SidebarSection::Unsettled | SidebarSection::Settled => (depth + 1) * 2,
    }
}

struct RootEntry<'a> {
    node: &'a SidebarThreadNode,
    project_title: &'a str,
    section: SidebarSection,
    summary: DescendantSummary,
    rank: u8,
    latest: Option<&'a str>,
}

impl Sidebar {
    pub fn row_screen_y(&self, row_idx: usize) -> Option<u16> {
        if row_idx < self.scroll_offset || row_idx >= self.rows.len() {
            return None;
        }
        let rel = (row_idx - self.scroll_offset) as u16;
        (rel < self.list_area.height).then_some(self.list_area.y + rel)
    }

    pub fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        let query = SearchQuery::parse(&self.filter_query);
        let filtering = !query.is_empty();

        let envs = self.resolved_environments();
        let multi_env = envs.len() > 1;

        for (env_id, env_label, connected, is_remote) in envs {
            let env_projects: Vec<&SidebarProjectNode> = self
                .snapshot
                .projects
                .iter()
                .filter(|p| p.env_id == env_id)
                .collect();
            let env_header_label = if multi_env { env_label.as_str() } else { "" };

            let section_rows = self.build_env_sections(
                &env_id,
                env_header_label,
                &env_projects,
                &query,
                filtering,
            );

            if filtering
                && section_rows.is_empty()
                && !(multi_env && query.env_label_matches(&env_label))
            {
                continue;
            }
            if !filtering && env_projects.is_empty() && !multi_env {
                continue;
            }

            if multi_env {
                rows.push(SidebarRow::Environment {
                    env_id: env_id.clone(),
                    label: env_label,
                    connected,
                    is_remote,
                });
            }
            rows.extend(section_rows);
        }

        if !self.snapshot.workflows.is_empty() {
            let matching_workflows: Vec<&WorkflowSummary> = self
                .snapshot
                .workflows
                .iter()
                .filter(|w| {
                    if !filtering {
                        return true;
                    }
                    let env_label = self
                        .snapshot
                        .environments
                        .iter()
                        .find(|e| e.id == w.env_id)
                        .map(|e| e.label.as_str())
                        .unwrap_or("");
                    query.workflow_matches(w, env_label)
                })
                .collect();
            if !matching_workflows.is_empty() {
                rows.push(SidebarRow::WorkflowsHeader);
                for wf in matching_workflows {
                    rows.push(SidebarRow::Workflow(wf.clone()));
                }
            }
        }

        self.rows = rows;
        if self.selected != super::NO_SELECTION && self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn resolved_environments(&self) -> Vec<(String, String, bool, bool)> {
        if !self.snapshot.environments.is_empty() {
            return self
                .snapshot
                .environments
                .iter()
                .map(|e| {
                    (
                        e.id.clone(),
                        e.label.clone(),
                        e.connected,
                        matches!(e.kind, EnvironmentKind::Remote),
                    )
                })
                .collect();
        }
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for proj in &self.snapshot.projects {
            if seen.insert(proj.env_id.clone()) {
                out.push((proj.env_id.clone(), proj.env_id.clone(), true, false));
            }
        }
        out
    }

    fn build_env_sections(
        &self,
        env_id: &str,
        env_label: &str,
        env_projects: &[&SidebarProjectNode],
        query: &SearchQuery,
        filtering: bool,
    ) -> Vec<SidebarRow> {
        let mut running_projects: Vec<(&SidebarProjectNode, Vec<RootEntry<'_>>)> = Vec::new();
        let mut unsettled: Vec<RootEntry<'_>> = Vec::new();
        let mut settled: Vec<RootEntry<'_>> = Vec::new();

        for proj in env_projects {
            let mut proj_running = Vec::new();
            for root in &proj.threads {
                let section = classify_root(root);
                if filtering && !query.root_matches(root, env_label, &proj.title, section) {
                    continue;
                }
                let entry = RootEntry {
                    node: root,
                    project_title: &proj.title,
                    section,
                    summary: DescendantSummary::of_subtree(root),
                    rank: subtree_attention_rank(root),
                    latest: subtree_latest_activity(root),
                };
                match section {
                    SidebarSection::Running => proj_running.push(entry),
                    SidebarSection::Unsettled => unsettled.push(entry),
                    SidebarSection::Settled => settled.push(entry),
                }
            }
            if !proj_running.is_empty() {
                sort_entries(&mut proj_running);
                running_projects.push((proj, proj_running));
            }
        }

        running_projects.sort_by(|(pa, ea), (pb, eb)| {
            let ra = ea.iter().map(|e| e.rank).min().unwrap_or(u8::MAX);
            let rb = eb.iter().map(|e| e.rank).min().unwrap_or(u8::MAX);
            let la = ea.iter().filter_map(|e| e.latest).max();
            let lb = eb.iter().filter_map(|e| e.latest).max();
            ra.cmp(&rb)
                .then_with(|| lb.cmp(&la))
                .then_with(|| pa.title.cmp(&pb.title))
                .then_with(|| pa.id.cmp(&pb.id))
        });
        sort_entries(&mut unsettled);
        sort_entries(&mut settled);

        let mut rows = Vec::new();

        // 1. Running section (open by default) — dropdowns ONLY for projects with active jobs.
        let running_count: usize = running_projects.iter().map(|(_, list)| list.len()).sum();
        if !filtering || running_count > 0 {
            let mut running_summary = DescendantSummary::default();
            for (_, list) in &running_projects {
                for entry in list {
                    running_summary.merge(entry.summary);
                }
            }
            let collapsed =
                !filtering && self.is_section_collapsed(env_id, SidebarSection::Running);
            rows.push(SidebarRow::Section {
                env_id: env_id.to_owned(),
                section: SidebarSection::Running,
                count: running_count,
                collapsed,
                attention: running_summary,
            });
            if !collapsed {
                for (proj, entries) in running_projects {
                    let proj_key = (proj.env_id.clone(), proj.id.clone());
                    let proj_collapsed = !filtering && self.collapsed_projects.contains(&proj_key);
                    let mut proj_summary = DescendantSummary::default();
                    for entry in &entries {
                        proj_summary.merge(entry.summary);
                    }
                    rows.push(SidebarRow::Project {
                        env_id: proj.env_id.clone(),
                        project_id: proj.id.clone(),
                        title: proj.title.clone(),
                        count: entries.len(),
                        collapsed: proj_collapsed,
                        attention: proj_summary,
                    });
                    if !proj_collapsed {
                        for entry in entries {
                            self.push_thread_rows(
                                entry.node,
                                env_label,
                                entry.project_title,
                                entry.section,
                                &[],
                                0,
                                query,
                                filtering,
                                &mut rows,
                            );
                        }
                    }
                }
            }
        }

        // 2. Unsettled section (open by default) — flat list with compact project context.
        if !filtering || !unsettled.is_empty() {
            let mut summary = DescendantSummary::default();
            for entry in &unsettled {
                summary.merge(entry.summary);
            }
            let collapsed =
                !filtering && self.is_section_collapsed(env_id, SidebarSection::Unsettled);
            rows.push(SidebarRow::Section {
                env_id: env_id.to_owned(),
                section: SidebarSection::Unsettled,
                count: unsettled.len(),
                collapsed,
                attention: summary,
            });
            if !collapsed {
                for entry in unsettled {
                    self.push_thread_rows(
                        entry.node,
                        env_label,
                        entry.project_title,
                        entry.section,
                        &[],
                        0,
                        query,
                        filtering,
                        &mut rows,
                    );
                }
            }
        }

        // 3. Settled section (collapsed by default) — flat list with compact project context.
        if !filtering || !settled.is_empty() {
            let mut summary = DescendantSummary::default();
            for entry in &settled {
                summary.merge(entry.summary);
            }
            let collapsed =
                !filtering && self.is_section_collapsed(env_id, SidebarSection::Settled);
            rows.push(SidebarRow::Section {
                env_id: env_id.to_owned(),
                section: SidebarSection::Settled,
                count: settled.len(),
                collapsed,
                attention: summary,
            });
            if !collapsed {
                for entry in settled {
                    self.push_thread_rows(
                        entry.node,
                        env_label,
                        entry.project_title,
                        entry.section,
                        &[],
                        0,
                        query,
                        filtering,
                        &mut rows,
                    );
                }
            }
        }

        rows
    }

    #[allow(clippy::too_many_arguments)]
    fn push_thread_rows<'a>(
        &self,
        node: &'a SidebarThreadNode,
        env_label: &str,
        project_title: &str,
        root_section: SidebarSection,
        ancestors: &[&'a SidebarThreadNode],
        depth: usize,
        query: &SearchQuery,
        filtering: bool,
        rows: &mut Vec<SidebarRow>,
    ) {
        let ctx = SearchContext {
            env_label,
            project_title,
            root_section,
            ancestors,
        };
        let subtree_match = if filtering {
            let m = query.match_node(node, &ctx);
            if !m.visible {
                return;
            }
            m
        } else {
            crate::tui::thread_search::SubtreeMatch {
                visible: true,
                expand_for_descendant: false,
            }
        };

        let has_children = !node.children.is_empty();
        let expanded = (filtering && subtree_match.expand_for_descendant)
            || self.expanded_threads.contains(&node.meta.thread_id);
        let is_focused = self
            .snapshot
            .focused_thread_id
            .as_deref()
            .is_some_and(|id| id == node.meta.thread_id);
        let has_window = self.snapshot.open_window_thread_ids.iter().any(|id| {
            if node.meta.env_id == "local" {
                id == &node.meta.thread_id
            } else {
                id.strip_prefix(&node.meta.env_id)
                    .and_then(|rest| rest.strip_prefix(':'))
                    == Some(node.meta.thread_id.as_str())
            }
        });
        rows.push(SidebarRow::Thread {
            env_id: node.meta.env_id.clone(),
            project_id: node.meta.project_id.clone(),
            project_title: project_title.to_owned(),
            section: root_section,
            meta: Box::new(node.meta.clone()),
            attention: node.attention.clone(),
            descendants: DescendantSummary::of_descendants(node),
            depth,
            has_children,
            expanded,
            is_focused,
            has_window,
        });
        if has_children && expanded {
            let mut next_ancestors = Vec::with_capacity(ancestors.len() + 1);
            next_ancestors.extend_from_slice(ancestors);
            next_ancestors.push(node);
            for child in &node.children {
                self.push_thread_rows(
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
                    Span::raw(terminal_text(&self.filter_query)),
                ])),
                filter_area,
            );
        }

        let view_h = list_area.height as usize;
        if self.selected < self.rows.len() {
            if self.selected < self.scroll_offset {
                self.scroll_offset = self.selected;
            } else if view_h > 0 && self.selected >= self.scroll_offset + view_h {
                self.scroll_offset = self.selected + 1 - view_h;
            }
        } else if self.scroll_offset >= self.rows.len() {
            self.scroll_offset = self.rows.len().saturating_sub(view_h);
        }

        let w = list_area.width as usize;
        let elapsed_ms = self.started_at.elapsed().as_millis();
        let trimmed_query = self.filter_query.trim();
        let lines: Vec<Line<'static>> = if self.rows.is_empty() {
            let msg = if !trimmed_query.is_empty() {
                format!("  No matches for \"{}\"", one_line(trimmed_query))
            } else {
                "  No projects or threads".to_owned()
            };
            vec![Line::styled(truncate_to_width(&msg, w), self.theme.dim())]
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
                Paragraph::new(truncate_to_width(&one_line(msg), w)).style(self.theme.warning()),
                toast_area,
            );
        }

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                &format!(
                    "{} hide · {} tree · d review · / search · n new · b next!",
                    self.shortcuts.labels.sidebar, self.shortcuts.labels.tree
                ),
                w,
            ))
            .style(self.theme.dim()),
            hint_area,
        );

        if let Some(modal) = &self.modal {
            modal.render(area, frame, self.theme);
        } else if let Some(inspector) = &self.workflow_inspector {
            inspector.render(area, frame, self.theme);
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
            SidebarRow::Section {
                section,
                count,
                collapsed,
                attention,
                ..
            } => {
                let arrow = if *collapsed { "▸" } else { "▾" };
                let mut badge_text = String::new();
                if *collapsed {
                    append_summary_badges(&mut badge_text, attention, elapsed_ms);
                }
                let header = format!("{arrow} {} ({count})", section.label());
                if selected {
                    Line::styled(
                        truncate_to_width(&format!("{header}{badge_text}"), width),
                        base_style,
                    )
                } else {
                    let mut spans = vec![Span::styled(
                        truncate_to_width(
                            &header,
                            width.saturating_sub(badge_text.chars().count()),
                        ),
                        self.theme.dim(),
                    )];
                    if *collapsed {
                        push_summary_badge_spans(&mut spans, attention, elapsed_ms, self.theme);
                    }
                    Line::from(spans)
                }
            }
            SidebarRow::Project {
                title,
                count,
                collapsed,
                attention,
                ..
            } => {
                let chevron = if *collapsed { "▸" } else { "▾" };
                let mut badge_text = String::new();
                if *collapsed {
                    append_summary_badges(&mut badge_text, attention, elapsed_ms);
                }
                let text = format!("  {chevron} {} ({count})", one_line(title));
                if selected {
                    Line::styled(
                        truncate_to_width(&format!("{text}{badge_text}"), width),
                        base_style,
                    )
                } else {
                    let mut spans = vec![Span::styled(
                        truncate_to_width(&text, width.saturating_sub(badge_text.chars().count())),
                        self.theme.bold(),
                    )];
                    if *collapsed {
                        push_summary_badge_spans(&mut spans, attention, elapsed_ms, self.theme);
                    }
                    Line::from(spans)
                }
            }
            SidebarRow::Thread {
                project_title,
                section,
                meta,
                attention,
                descendants,
                depth,
                has_children,
                expanded,
                is_focused,
                has_window,
                ..
            } => {
                let indent = " ".repeat(thread_indent_cols(*section, *depth));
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

                let show_desc = *has_children && !*expanded;
                let desc_blocked = show_desc && (attention.bubbled_blocked || descendants.blocked);
                let desc_failed =
                    show_desc && descendants.failed && attention.state != AttentionState::Failed;
                let desc_working =
                    show_desc && descendants.working && attention.state != AttentionState::Working;
                let desc_unread = show_desc
                    && descendants.unread
                    && attention.state != AttentionState::DoneUnread;
                let show_deferred = attention.has_deferred || (show_desc && descendants.deferred);
                let total_queued =
                    attention.queued_count + if show_desc { descendants.queued } else { 0 };

                let mut suffixes = String::new();
                if meta.is_side_chat() {
                    suffixes.push_str(" [side]");
                } else if meta.is_subagent() {
                    suffixes.push_str(" [sub]");
                }
                if desc_blocked {
                    suffixes.push_str(" ▲");
                }
                if desc_failed {
                    suffixes.push_str(" ✖");
                }
                if desc_working {
                    suffixes.push(' ');
                    suffixes.push_str(spinner_frame(elapsed_ms));
                }
                if desc_unread {
                    suffixes.push_str(" ●");
                }
                if show_deferred {
                    suffixes.push_str(" (def)");
                }
                if total_queued > 0 {
                    suffixes.push_str(&format!(" +{total_queued}"));
                }
                if *has_window {
                    suffixes.push_str(" ⧉");
                }

                // Flat Unsettled / Settled root rows display compact project context.
                let show_proj = *depth == 0
                    && matches!(section, SidebarSection::Unsettled | SidebarSection::Settled)
                    && !project_title.is_empty();

                let title = one_line(&meta.title);
                let prefix_w =
                    indent.len() + tree_glyph.chars().count() + badge_str.chars().count() + 1;
                let suffix_w = suffixes.chars().count();
                let rem = width.saturating_sub(prefix_w + suffix_w);

                let (short_title, proj_suffix) = if show_proj && rem >= 10 {
                    let clean_proj = one_line(project_title);
                    let max_proj = (rem / 3).clamp(4, 12);
                    let trunc_proj = truncate_to_width(&clean_proj, max_proj);
                    let proj_tag = format!(" · {trunc_proj}");
                    let proj_w = proj_tag.chars().count();
                    let max_title = rem.saturating_sub(proj_w).max(4);
                    (truncate_to_width(&title, max_title), proj_tag)
                } else {
                    (truncate_to_width(&title, rem.max(4)), String::new())
                };

                if selected {
                    let full = format!(
                        "{indent}{tree_glyph}{badge_str} {short_title}{proj_suffix}{suffixes}"
                    );
                    Line::styled(truncate_to_width(&full, width), base_style)
                } else {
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
                    if !proj_suffix.is_empty() {
                        spans.push(Span::styled(proj_suffix, self.theme.dim()));
                    }
                    if meta.is_side_chat() {
                        spans.push(Span::styled(" [side]", self.theme.accent()));
                    } else if meta.is_subagent() {
                        spans.push(Span::styled(" [sub]", self.theme.warning()));
                    }
                    if desc_blocked {
                        spans.push(Span::styled(" ▲", self.theme.warning_bold()));
                    }
                    if desc_failed {
                        spans.push(Span::styled(" ✖", self.theme.error()));
                    }
                    if desc_working {
                        spans.push(Span::styled(
                            format!(" {}", spinner_frame(elapsed_ms)),
                            self.theme.accent(),
                        ));
                    }
                    if desc_unread {
                        spans.push(Span::styled(" ●", self.theme.success()));
                    }
                    if show_deferred {
                        spans.push(Span::styled(" (def)", self.theme.dim()));
                    }
                    if total_queued > 0 {
                        spans.push(Span::styled(
                            format!(" +{total_queued}"),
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
                let text = format!(
                    "  {badge} {} · {}",
                    one_line(&wf.title),
                    one_line(&wf.status)
                );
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

fn sort_entries(entries: &mut [RootEntry<'_>]) {
    entries.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| b.latest.cmp(&a.latest))
            .then_with(|| a.node.meta.title.cmp(&b.node.meta.title))
            .then_with(|| a.node.meta.thread_id.cmp(&b.node.meta.thread_id))
    });
}

fn append_summary_badges(out: &mut String, summary: &DescendantSummary, elapsed_ms: u128) {
    if summary.blocked {
        out.push_str(" !");
    }
    if summary.failed {
        out.push_str(" ✖");
    }
    if summary.working {
        out.push(' ');
        out.push_str(spinner_frame(elapsed_ms));
    }
    if summary.unread {
        out.push_str(" ●");
    }
    if summary.deferred {
        out.push_str(" (def)");
    }
    if summary.queued > 0 {
        out.push_str(&format!(" +{}", summary.queued));
    }
}

fn push_summary_badge_spans(
    spans: &mut Vec<Span<'static>>,
    summary: &DescendantSummary,
    elapsed_ms: u128,
    theme: crate::theme::Theme,
) {
    if summary.blocked {
        spans.push(Span::styled(" !", theme.warning_bold()));
    }
    if summary.failed {
        spans.push(Span::styled(" ✖", theme.error()));
    }
    if summary.working {
        spans.push(Span::styled(
            format!(" {}", spinner_frame(elapsed_ms)),
            theme.accent(),
        ));
    }
    if summary.unread {
        spans.push(Span::styled(" ●", theme.success()));
    }
    if summary.deferred {
        spans.push(Span::styled(" (def)", theme.dim()));
    }
    if summary.queued > 0 {
        spans.push(Span::styled(
            format!(" +{}", summary.queued),
            theme.accent(),
        ));
    }
}
