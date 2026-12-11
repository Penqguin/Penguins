use super::{Sidebar, SidebarRow};
use crate::protocol::{AttentionState, SidebarProjectNode, SidebarThreadNode, WorkflowSummary};
use crate::theme::{spinner_frame, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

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
                Paragraph::new(truncate_to_width(&one_line(msg), w)).style(self.theme.warning()),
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
