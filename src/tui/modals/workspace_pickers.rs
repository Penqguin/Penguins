use super::{
    ListKeyAction, ModalOutcome, ModalResult, ProjectModalChoice, clean_filter_text, fuzzy_rank,
    handle_filter_list_key,
};
use crate::models::{default_selection, format_model_selection};
use crate::one_line;
use crate::protocol::{
    BranchInfo, ModelCatalogEntry, ModelSelection, SidebarProjectNode, WorkspaceTarget,
};
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use ratatui_textarea::{CursorMove, TextArea};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// 1. Model + provider options picker
// ---------------------------------------------------------------------------

pub struct ModelPickerModal {
    entries: Vec<ModelCatalogEntry>,
    option_values: Vec<BTreeMap<String, String>>,
    filter: String,
    filtered: Vec<usize>,
    selected: usize,
    focused_option_idx: usize,
}

impl ModelPickerModal {
    pub fn new(entries: Vec<ModelCatalogEntry>, current: Option<&ModelSelection>) -> Self {
        let mut option_values: Vec<BTreeMap<String, String>> = entries
            .iter()
            .map(|e| default_selection(e).options)
            .collect();
        let mut initial_selected = 0usize;
        if let Some(cur) = current
            && let Some(pos) = entries
                .iter()
                .position(|e| e.instance_id == cur.instance_id && e.slug == cur.model)
        {
            initial_selected = pos;
            for (k, v) in &cur.options {
                option_values[pos].insert(k.clone(), v.clone());
            }
        }
        let filtered: Vec<usize> = (0..entries.len()).collect();
        Self {
            entries,
            option_values,
            filter: String::new(),
            filtered,
            selected: initial_selected,
            focused_option_idx: 0,
        }
    }

    fn refilter(&mut self) {
        let mut ranked: Vec<(u8, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let hay = format!(
                    "{} {} {}",
                    entry.display_name,
                    entry.qualified_name(),
                    entry.provider_name
                );
                fuzzy_rank(&hay, &self.filter).map(|rank| (rank, idx))
            })
            .collect();
        ranked.sort_by_key(|&(rank, idx)| (rank, idx));
        self.filtered = ranked.into_iter().map(|(_, idx)| idx).collect();
        if self.selected >= self.filtered.len() {
            self.selected = 0;
        }
        self.focused_option_idx = 0;
    }

    fn current_entry_idx(&self) -> Option<usize> {
        self.filtered.get(self.selected).copied()
    }

    fn cycle_option(&mut self, forward: bool) {
        let Some(entry_idx) = self.current_entry_idx() else {
            return;
        };
        let entry = &self.entries[entry_idx];
        let Some(opt) = entry.options.get(self.focused_option_idx) else {
            return;
        };
        if opt.values.is_empty() {
            return;
        }
        let cur_val = self.option_values[entry_idx]
            .get(&opt.id)
            .map(String::as_str)
            .unwrap_or("");
        let cur_pos = opt.values.iter().position(|v| v == cur_val).unwrap_or(0);
        let next_pos = if forward {
            (cur_pos + 1) % opt.values.len()
        } else if cur_pos == 0 {
            opt.values.len() - 1
        } else {
            cur_pos - 1
        };
        self.option_values[entry_idx].insert(opt.id.clone(), opt.values[next_pos].clone());
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => ModalOutcome::Cancel,
            KeyCode::Char('c') if ctrl => ModalOutcome::Cancel,
            KeyCode::Up => {
                if !self.filtered.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.filtered.len() - 1
                    } else {
                        self.selected - 1
                    };
                    self.focused_option_idx = 0;
                }
                ModalOutcome::Continue
            }
            KeyCode::Down => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1) % self.filtered.len();
                    self.focused_option_idx = 0;
                }
                ModalOutcome::Continue
            }
            KeyCode::Left => {
                self.cycle_option(false);
                ModalOutcome::Continue
            }
            KeyCode::Right | KeyCode::Char(' ')
                if self.filter.is_empty() || key.code == KeyCode::Right =>
            {
                self.cycle_option(true);
                ModalOutcome::Continue
            }
            KeyCode::Tab => {
                if let Some(idx) = self.current_entry_idx()
                    && !self.entries[idx].options.is_empty()
                {
                    self.focused_option_idx =
                        (self.focused_option_idx + 1) % self.entries[idx].options.len();
                }
                ModalOutcome::Continue
            }
            KeyCode::Enter => {
                let Some(entry_idx) = self.current_entry_idx() else {
                    return ModalOutcome::Cancel;
                };
                let entry = &self.entries[entry_idx];
                let selection = ModelSelection {
                    instance_id: entry.instance_id.clone(),
                    model: entry.slug.clone(),
                    options: self.option_values[entry_idx].clone(),
                };
                ModalOutcome::Submit(ModalResult::Model(selection))
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
                ModalOutcome::Continue
            }
            KeyCode::Char(c)
                if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() =>
            {
                self.filter.push(c);
                self.refilter();
                ModalOutcome::Continue
            }
            _ => ModalOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(
                " Model & Provider Options ",
                theme.accent_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 4 || inner.width < 10 {
            return;
        }
        let [filter_area, list_area, opts_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .areas(inner);

        let filter_line = Line::from(vec![
            Span::styled("Filter: ", theme.dim()),
            Span::raw(clean_filter_text(&self.filter)),
        ]);
        frame.render_widget(Paragraph::new(filter_line), filter_area);

        let w = list_area.width as usize;
        let visible_rows = list_area.height as usize;
        let start = self.selected.saturating_sub(visible_rows.saturating_sub(1));
        let mut lines = Vec::new();
        if self.filtered.is_empty() {
            lines.push(Line::styled("  No matching models", theme.dim()));
        } else {
            for (pos, &entry_idx) in self
                .filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(visible_rows)
            {
                let entry = &self.entries[entry_idx];
                let sel = ModelSelection {
                    instance_id: entry.instance_id.clone(),
                    model: entry.slug.clone(),
                    options: self.option_values[entry_idx].clone(),
                };
                let label = one_line(&format_model_selection(&sel, &self.entries));
                let qualified = one_line(&entry.qualified_name());
                let provider = one_line(&entry.provider_name);
                let active = pos == self.selected;
                let marker = if active { "› " } else { "  " };
                let row = format!("{marker}{qualified} · {label} · {provider}");
                let style = if active {
                    theme.selected()
                } else {
                    Style::default()
                };
                lines.push(Line::styled(truncate_to_width(&row, w), style));
            }
        }
        frame.render_widget(Paragraph::new(lines), list_area);

        let opt_lines = if let Some(entry_idx) = self.current_entry_idx() {
            let entry = &self.entries[entry_idx];
            if entry.options.is_empty() {
                vec![
                    Line::styled("Options: none for this model", theme.dim()),
                    Line::raw(""),
                ]
            } else {
                let mut spans = vec![Span::styled("Options: ", theme.dim())];
                for (oi, opt) in entry.options.iter().enumerate() {
                    let val = self.option_values[entry_idx]
                        .get(&opt.id)
                        .map(String::as_str)
                        .unwrap_or("default");
                    let focused = oi == self.focused_option_idx;
                    let pill = format!("[{}: {}]", one_line(&opt.label), one_line(val));
                    let style = if focused {
                        theme.accent_bold()
                    } else {
                        theme.dim()
                    };
                    spans.push(Span::styled(pill, style));
                    spans.push(Span::raw(" "));
                }
                vec![Line::from(spans), Line::raw("")]
            }
        } else {
            vec![Line::raw(""), Line::raw("")]
        };
        frame.render_widget(Paragraph::new(opt_lines), opts_area);

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓ model · ←→ cycle option · Tab next option · Enter select · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Worktree base branch + optional branch name sub-picker
// ---------------------------------------------------------------------------

pub struct WorktreePickerModal {
    branches: Vec<BranchInfo>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
    branch_name_input: TextArea<'static>,
    editing_branch_name: bool,
    branch_only: bool,
}

impl WorktreePickerModal {
    pub fn new(branches: Vec<BranchInfo>, current: &WorkspaceTarget) -> Self {
        let mut selected = branches.iter().position(|b| b.is_default).unwrap_or(0);
        let mut branch_name_input = TextArea::default();
        branch_name_input.set_cursor_line_style(Style::default());
        branch_name_input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        branch_name_input.set_placeholder_text("optional new branch name (leave blank for auto)");

        if let WorkspaceTarget::NewWorktree {
            base_ref,
            branch_name,
        } = current
        {
            if let Some(pos) = branches.iter().position(|b| &b.name == base_ref) {
                selected = pos;
            }
            if let Some(name) = branch_name {
                branch_name_input.insert_str(one_line(name));
                branch_name_input.move_cursor(CursorMove::End);
            }
        }
        let filtered: Vec<usize> = (0..branches.len()).collect();
        Self {
            branches,
            filtered,
            selected,
            filter: String::new(),
            branch_name_input,
            editing_branch_name: false,
            branch_only: false,
        }
    }

    /// Creates a branch picker that selects a branch for the current checkout (or updates base ref)
    /// without forcing a new git worktree.
    pub fn for_branch(branches: Vec<BranchInfo>, current_branch: Option<&str>) -> Self {
        let mut selected = current_branch
            .and_then(|cur| branches.iter().position(|b| b.name == cur))
            .or_else(|| branches.iter().position(|b| b.is_default))
            .unwrap_or(0);
        if selected >= branches.len() {
            selected = 0;
        }
        let mut branch_name_input = TextArea::default();
        branch_name_input.set_cursor_line_style(Style::default());
        branch_name_input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let filtered: Vec<usize> = (0..branches.len()).collect();
        Self {
            branches,
            filtered,
            selected,
            filter: String::new(),
            branch_name_input,
            editing_branch_name: false,
            branch_only: true,
        }
    }

    fn refilter(&mut self) {
        let mut ranked: Vec<(u8, usize)> = self
            .branches
            .iter()
            .enumerate()
            .filter_map(|(idx, b)| fuzzy_rank(&b.name, &self.filter).map(|r| (r, idx)))
            .collect();
        ranked.sort_by_key(|&(r, idx)| (r, idx));
        self.filtered = ranked.into_iter().map(|(_, idx)| idx).collect();
        if self.selected >= self.filtered.len() {
            self.selected = 0;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            return ModalOutcome::Cancel;
        }
        if !self.branch_only && (key.code == KeyCode::Tab || key.code == KeyCode::BackTab) {
            self.editing_branch_name = !self.editing_branch_name;
            return ModalOutcome::Continue;
        }
        if (alt && key.code == KeyCode::Char('c')) || (ctrl && key.code == KeyCode::Char('x')) {
            if self.branch_only {
                return ModalOutcome::Submit(ModalResult::Branch(String::new()));
            }
            return ModalOutcome::Submit(ModalResult::Worktree(WorkspaceTarget::CurrentCheckout));
        }
        if key.code == KeyCode::Enter {
            let selected_branch = self
                .filtered
                .get(self.selected)
                .and_then(|&idx| self.branches.get(idx))
                .map(|b| b.name.clone())
                .or_else(|| {
                    let trimmed = self.filter.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                })
                .unwrap_or_else(|| "HEAD".to_owned());
            if self.branch_only {
                return ModalOutcome::Submit(ModalResult::Branch(selected_branch));
            }
            let raw_name = one_line(&self.branch_name_input.lines().join(""));
            let branch_name = (!raw_name.is_empty()).then_some(raw_name);
            return ModalOutcome::Submit(ModalResult::Worktree(WorkspaceTarget::NewWorktree {
                base_ref: selected_branch,
                branch_name,
            }));
        }

        if self.editing_branch_name {
            self.branch_name_input.input(key);
            return ModalOutcome::Continue;
        }

        match key.code {
            KeyCode::Up if !self.filtered.is_empty() => {
                self.selected = if self.selected == 0 {
                    self.filtered.len() - 1
                } else {
                    self.selected - 1
                };
            }
            KeyCode::Down if !self.filtered.is_empty() => {
                self.selected = (self.selected + 1) % self.filtered.len();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
        ModalOutcome::Continue
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let title = if self.branch_only {
            " Select Branch (current checkout) "
        } else {
            " New Worktree · Base Branch "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(title, theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 5 || inner.width < 12 {
            return;
        }
        let name_rows = if self.branch_only { 0 } else { 1 };
        let [
            filter_area,
            list_area,
            name_label_area,
            name_input_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(name_rows),
            Constraint::Length(name_rows),
            Constraint::Length(1),
        ])
        .areas(inner);

        let filter_label = if self.branch_only {
            "Branch filter: "
        } else {
            "Base filter: "
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(filter_label, theme.dim()),
                Span::raw(clean_filter_text(&self.filter)),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let mut lines = Vec::new();
        if self.filtered.is_empty() {
            lines.push(Line::styled("  No matching branches", theme.dim()));
        } else {
            for (pos, &idx) in self.filtered.iter().enumerate().skip(start).take(visible) {
                let b = &self.branches[idx];
                let active = pos == self.selected && !self.editing_branch_name;
                let marker = if pos == self.selected { "› " } else { "  " };
                let mut tags = Vec::new();
                if b.is_default {
                    tags.push("default");
                }
                if b.is_remote {
                    tags.push("remote");
                }
                let suffix = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                let text = format!("{marker}{}{suffix}", one_line(&b.name));
                let style = if active {
                    theme.selected()
                } else if pos == self.selected {
                    theme.accent_bold()
                } else {
                    Style::default()
                };
                lines.push(Line::styled(truncate_to_width(&text, w), style));
            }
        }
        frame.render_widget(Paragraph::new(lines), list_area);

        if !self.branch_only {
            let label_style = if self.editing_branch_name {
                theme.accent_bold()
            } else {
                theme.dim()
            };
            frame.render_widget(
                Paragraph::new("Custom branch name (optional):").style(label_style),
                name_label_area,
            );
            frame.render_widget(&self.branch_name_input, name_input_area);
        }
        let hint = if self.branch_only {
            "↑↓ branch · Enter use branch · Alt+c clear · Esc cancel"
        } else {
            "↑↓ base · Tab branch name · Alt+c current checkout · Enter confirm · Esc cancel"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Project picker / register current directory
// ---------------------------------------------------------------------------

enum ProjectEntry {
    RegisterCwd { env_id: String, path: String },
    Existing(SidebarProjectNode),
}

pub struct ProjectPickerModal {
    entries: Vec<ProjectEntry>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
}

impl ProjectPickerModal {
    pub fn new(projects: Vec<SidebarProjectNode>, default_env_id: String, cwd: String) -> Self {
        let cwd_clean = cwd.trim_end_matches('/');
        let cwd_registered = !cwd_clean.is_empty()
            && projects.iter().any(|p| {
                p.env_id == default_env_id
                    && crate::files::paths_refer_to_same_dir(&p.workspace_root, &cwd)
            });
        let mut entries = Vec::new();
        if !cwd_clean.is_empty() && !cwd_registered {
            entries.push(ProjectEntry::RegisterCwd {
                env_id: default_env_id,
                path: cwd,
            });
        }
        for p in projects {
            entries.push(ProjectEntry::Existing(p));
        }
        let filtered: Vec<usize> = (0..entries.len()).collect();
        Self {
            entries,
            filtered,
            selected: 0,
            filter: String::new(),
        }
    }

    fn refilter(&mut self) {
        let mut ranked: Vec<(u8, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let hay = match entry {
                    ProjectEntry::RegisterCwd { path, .. } => {
                        format!("register current directory {path}")
                    }
                    ProjectEntry::Existing(p) => format!("{} {}", p.title, p.workspace_root),
                };
                fuzzy_rank(&hay, &self.filter).map(|r| (r, idx))
            })
            .collect();
        ranked.sort_by_key(|&(r, idx)| (r, idx));
        self.filtered = ranked.into_iter().map(|(_, idx)| idx).collect();
        if self.selected >= self.filtered.len() {
            self.selected = 0;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        match handle_filter_list_key(
            key,
            self.filtered.len(),
            &mut self.selected,
            &mut self.filter,
        ) {
            ListKeyAction::Cancel => ModalOutcome::Cancel,
            ListKeyAction::FilterChanged => {
                self.refilter();
                ModalOutcome::Continue
            }
            ListKeyAction::Continue => ModalOutcome::Continue,
            ListKeyAction::Submit => {
                let Some(&idx) = self.filtered.get(self.selected) else {
                    return ModalOutcome::Cancel;
                };
                match &self.entries[idx] {
                    ProjectEntry::RegisterCwd { env_id, path } => ModalOutcome::Submit(
                        ModalResult::Project(ProjectModalChoice::RegisterCwd {
                            env_id: env_id.clone(),
                            path: path.clone(),
                        }),
                    ),
                    ProjectEntry::Existing(p) => {
                        ModalOutcome::Submit(ModalResult::Project(ProjectModalChoice::Open {
                            env_id: p.env_id.clone(),
                            project_id: p.id.clone(),
                        }))
                    }
                }
            }
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(" Projects ", theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 10 {
            return;
        }
        let [filter_area, list_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Filter: ", theme.dim()),
                Span::raw(clean_filter_text(&self.filter)),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let lines: Vec<Line<'static>> = if self.filtered.is_empty() {
            vec![Line::styled("  No matching projects", theme.dim())]
        } else {
            self.filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
                .map(|(pos, &idx)| {
                    let active = pos == self.selected;
                    let marker = if active { "› " } else { "  " };
                    let text = match &self.entries[idx] {
                        ProjectEntry::RegisterCwd { path, .. } => {
                            format!("{marker}+ Register current directory ({})", one_line(path))
                        }
                        ProjectEntry::Existing(p) => {
                            format!(
                                "{marker}{} · {}",
                                one_line(&p.title),
                                one_line(&p.workspace_root)
                            )
                        }
                    };
                    let style = if active {
                        theme.selected()
                    } else {
                        Style::default()
                    };
                    Line::styled(truncate_to_width(&text, w), style)
                })
                .collect()
        };
        frame.render_widget(Paragraph::new(lines), list_area);
        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓ select · Enter open/register · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}
