//! In-pane alt-screen modals and inline Pending Request cards.
//!
//! # Contracts
//! - **Modal widgets:** Model + provider options picker, Worktree base/branch picker,
//!   Project switcher/register, Skills browser, Thread switcher (`--no-tmux`), Rename
//!   input, Archive/Delete confirmation (displaying active Companion shell job warnings
//!   and an **unchecked-by-default** clean-worktree removal checkbox), Help, and `Ctrl+P`
//!   Command Palette.
//! - **Inline [`PendingRequestCard`]:** Renders approval decisions and multi-step/multi-select
//!   user input questions inline above the Composer; pressing `Esc` defers the request by
//!   its ID without clearing the Composer Draft (ADR-0003).

use crate::models::{default_selection, format_model_selection};
use crate::protocol::{
    AttentionState, BranchInfo, ModelCatalogEntry, ModelSelection, SidebarProjectNode,
    WorkspaceTarget,
};
use crate::requests::{Choice, Decision, Question, Request, Response, default_decisions};
use crate::skills::Skill;
use crate::theme::{Theme, display_width, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui_textarea::{CursorMove, TextArea};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectModalChoice {
    Open { env_id: String, project_id: String },
    RegisterCwd { env_id: String, path: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    NewThread,
    SwitchThread,
    SelectModel,
    SelectSkill,
    SwitchProject,
    RegisterCwd,
    OpenShell,
    OpenActivitySplit,
    RenameThread,
    ArchiveDeleteThread,
    CopyLastReply,
    NextBlocked,
    ToggleMouse,
    RefreshTranscript,
    InterruptTurn,
    ReopenRequests,
    ResumeQueue,
    ShowHelp,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalResult {
    Model(ModelSelection),
    Worktree(WorkspaceTarget),
    Project(ProjectModalChoice),
    Skill(String),
    Thread {
        env_id: String,
        thread_id: String,
    },
    Rename {
        env_id: String,
        thread_id: String,
        title: String,
    },
    ArchiveDelete {
        env_id: String,
        thread_id: String,
        delete: bool,
        remove_clean_worktree: bool,
    },
    Palette(PaletteAction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalOutcome {
    Continue,
    Submit(ModalResult),
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadPickerItem {
    pub env_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub project_title: String,
    pub title: String,
    pub status: String,
    pub attention: AttentionState,
    pub branch: Option<String>,
}

pub enum Modal {
    ModelPicker(ModelPickerModal),
    WorktreePicker(WorktreePickerModal),
    ProjectPicker(ProjectPickerModal),
    SkillPicker(SkillPickerModal),
    ThreadPicker(ThreadPickerModal),
    RenameThread(RenameThreadModal),
    ArchiveDelete(ArchiveDeleteModal),
    CommandPalette(CommandPaletteModal),
    Help(HelpModal),
}

impl Modal {
    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        match self {
            Self::ModelPicker(m) => m.handle_key(key),
            Self::WorktreePicker(m) => m.handle_key(key),
            Self::ProjectPicker(m) => m.handle_key(key),
            Self::SkillPicker(m) => m.handle_key(key),
            Self::ThreadPicker(m) => m.handle_key(key),
            Self::RenameThread(m) => m.handle_key(key),
            Self::ArchiveDelete(m) => m.handle_key(key),
            Self::CommandPalette(m) => m.handle_key(key),
            Self::Help(m) => m.handle_key(key),
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, area: Rect) -> ModalOutcome {
        let popup = self.desired_area(area);
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind
            && !rect_contains(popup, mouse.column, mouse.row)
        {
            return ModalOutcome::Cancel;
        }
        if let Self::ArchiveDelete(m) = self {
            return m.handle_mouse(mouse, popup);
        }
        ModalOutcome::Continue
    }

    pub fn desired_area(&self, area: Rect) -> Rect {
        let (max_w, max_h) = match self {
            Self::ModelPicker(_) => (76, 18),
            Self::WorktreePicker(_) => (72, 18),
            Self::ProjectPicker(_) => (76, 16),
            Self::SkillPicker(_) => (74, 16),
            Self::ThreadPicker(_) => (78, 18),
            Self::RenameThread(_) => (60, 7),
            Self::ArchiveDelete(m) => {
                let job_rows = if m.running_jobs.is_empty() {
                    0
                } else {
                    m.running_jobs.len().min(4) + 2
                };
                (68, (11 + job_rows) as u16)
            }
            Self::CommandPalette(_) => (68, 18),
            Self::Help(_) => (74, 20),
        };
        centered_rect(area, max_w, max_h)
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let popup = self.desired_area(area);
        frame.render_widget(Clear, popup);
        match self {
            Self::ModelPicker(m) => m.render(popup, frame, theme),
            Self::WorktreePicker(m) => m.render(popup, frame, theme),
            Self::ProjectPicker(m) => m.render(popup, frame, theme),
            Self::SkillPicker(m) => m.render(popup, frame, theme),
            Self::ThreadPicker(m) => m.render(popup, frame, theme),
            Self::RenameThread(m) => m.render(popup, frame, theme),
            Self::ArchiveDelete(m) => m.render(popup, frame, theme),
            Self::CommandPalette(m) => m.render(popup, frame, theme),
            Self::Help(m) => m.render(popup, frame, theme),
        }
    }
}

pub fn centered_rect(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let w = max_width
        .min(area.width.saturating_sub(2))
        .max(16)
        .min(area.width);
    let h = max_height
        .min(area.height.saturating_sub(2))
        .max(5)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

fn fuzzy_rank(haystack: &str, needle: &str) -> Option<u8> {
    let needle = needle.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Some(0);
    }
    let lower = haystack.to_ascii_lowercase();
    if lower == needle {
        return Some(0);
    }
    if lower.starts_with(&needle) {
        return Some(1);
    }
    if lower.contains(&needle) {
        return Some(2);
    }
    let mut chars = needle.chars();
    let mut target = chars.next()?;
    for ch in lower.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return Some(3),
            }
        }
    }
    None
}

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
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
            Span::raw(&self.filter),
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
                let label = format_model_selection(&sel, &self.entries);
                let active = pos == self.selected;
                let marker = if active { "› " } else { "  " };
                let row = format!("{marker}{label} · {}", entry.provider_name);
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
                    let pill = format!("[{}: {val}]", opt.label);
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
                branch_name_input.insert_str(name);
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
        if key.code == KeyCode::Tab || key.code == KeyCode::BackTab {
            self.editing_branch_name = !self.editing_branch_name;
            return ModalOutcome::Continue;
        }
        if (alt && key.code == KeyCode::Char('c')) || (ctrl && key.code == KeyCode::Char('x')) {
            return ModalOutcome::Submit(ModalResult::Worktree(WorkspaceTarget::CurrentCheckout));
        }
        if key.code == KeyCode::Enter {
            let base_ref = self
                .filtered
                .get(self.selected)
                .and_then(|&idx| self.branches.get(idx))
                .map(|b| b.name.clone())
                .or_else(|| {
                    let trimmed = self.filter.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                })
                .unwrap_or_else(|| "HEAD".to_owned());
            let raw_name = self.branch_name_input.lines().join("");
            let branch_name = (!raw_name.trim().is_empty()).then(|| raw_name.trim().to_owned());
            return ModalOutcome::Submit(ModalResult::Worktree(WorkspaceTarget::NewWorktree {
                base_ref,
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
            KeyCode::Char(c) if !ctrl && !alt => {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
        ModalOutcome::Continue
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(
                " New Worktree · Base Branch ",
                theme.accent_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 5 || inner.width < 12 {
            return;
        }
        let [
            filter_area,
            list_area,
            name_label_area,
            name_input_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Base filter: ", theme.dim()),
                Span::raw(&self.filter),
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
                let text = format!("{marker}{}{suffix}", b.name);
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
        frame.render_widget(
            Paragraph::new(truncate_to_width(
                "↑↓ base · Tab branch name · Alt+c current checkout · Enter confirm · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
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
            && projects
                .iter()
                .any(|p| p.workspace_root.trim_end_matches('/') == cwd_clean);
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
                }
                ModalOutcome::Continue
            }
            KeyCode::Down => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1) % self.filtered.len();
                }
                ModalOutcome::Continue
            }
            KeyCode::Enter => {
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
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
                ModalOutcome::Continue
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
                Span::raw(&self.filter),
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
                            format!("{marker}+ Register current directory ({path})")
                        }
                        ProjectEntry::Existing(p) => {
                            format!("{marker}{} · {}", one_line(&p.title), p.workspace_root)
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

// ---------------------------------------------------------------------------
// 4. Skills picker ($skill)
// ---------------------------------------------------------------------------

pub struct SkillPickerModal {
    skills: Vec<Skill>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
}

impl SkillPickerModal {
    pub fn new(skills: Vec<Skill>) -> Self {
        let filtered = (0..skills.len()).collect();
        Self {
            skills,
            filtered,
            selected: 0,
            filter: String::new(),
        }
    }

    fn refilter(&mut self) {
        let mut ranked: Vec<(u8, usize)> = self
            .skills
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                let hay = format!("{} {} {}", s.name, s.description, s.scope);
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
                }
                ModalOutcome::Continue
            }
            KeyCode::Down => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1) % self.filtered.len();
                }
                ModalOutcome::Continue
            }
            KeyCode::Enter => {
                let Some(&idx) = self.filtered.get(self.selected) else {
                    return ModalOutcome::Cancel;
                };
                ModalOutcome::Submit(ModalResult::Skill(self.skills[idx].name.clone()))
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
                ModalOutcome::Continue
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
            .title(Span::styled(" Skills ($skill) ", theme.accent_bold()));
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
                Span::raw(&self.filter),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let lines: Vec<Line<'static>> = if self.filtered.is_empty() {
            vec![Line::styled("  No skills available", theme.dim())]
        } else {
            self.filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
                .map(|(pos, &idx)| {
                    let s = &self.skills[idx];
                    let active = pos == self.selected;
                    let marker = if active { "› " } else { "  " };
                    let text = if s.description.is_empty() {
                        format!("{marker}${} [{}]", s.name, s.scope)
                    } else {
                        format!("{marker}${} [{}] · {}", s.name, s.scope, s.description)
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
                "↑↓ select · Enter insert $skill · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Thread Picker modal (Ctrl+T / /threads in standalone or single-pane)
// ---------------------------------------------------------------------------

pub struct ThreadPickerModal {
    threads: Vec<ThreadPickerItem>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
}

impl ThreadPickerModal {
    pub fn new(threads: Vec<ThreadPickerItem>, current_thread_id: Option<&str>) -> Self {
        let selected = current_thread_id
            .and_then(|id| threads.iter().position(|t| t.thread_id == id))
            .unwrap_or(0);
        let filtered = (0..threads.len()).collect();
        Self {
            threads,
            filtered,
            selected,
            filter: String::new(),
        }
    }

    fn refilter(&mut self) {
        let mut ranked: Vec<(u8, usize)> = self
            .threads
            .iter()
            .enumerate()
            .filter_map(|(idx, t)| {
                let hay = format!(
                    "{} {} {}",
                    t.title,
                    t.project_title,
                    t.branch.as_deref().unwrap_or("")
                );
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
                }
                ModalOutcome::Continue
            }
            KeyCode::Down => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1) % self.filtered.len();
                }
                ModalOutcome::Continue
            }
            KeyCode::Enter => {
                let Some(&idx) = self.filtered.get(self.selected) else {
                    return ModalOutcome::Cancel;
                };
                let t = &self.threads[idx];
                ModalOutcome::Submit(ModalResult::Thread {
                    env_id: t.env_id.clone(),
                    thread_id: t.thread_id.clone(),
                })
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
                ModalOutcome::Continue
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
            .title(Span::styled(" Threads ", theme.accent_bold()));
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
                Span::raw(&self.filter),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let lines: Vec<Line<'static>> = if self.filtered.is_empty() {
            vec![Line::styled("  No matching threads", theme.dim())]
        } else {
            self.filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
                .map(|(pos, &idx)| {
                    let t = &self.threads[idx];
                    let active = pos == self.selected;
                    let marker = if active { "› " } else { "  " };
                    let branch = t
                        .branch
                        .as_deref()
                        .map(|b| format!(" ({b})"))
                        .unwrap_or_default();
                    let text = format!(
                        "{marker}[{}] {} · {}{branch}",
                        t.attention.label(),
                        one_line(&t.title),
                        one_line(&t.project_title)
                    );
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
                "↑↓ select · Enter open · Esc cancel",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Thread rename input modal
// ---------------------------------------------------------------------------

pub struct RenameThreadModal {
    env_id: String,
    thread_id: String,
    input: TextArea<'static>,
    error_hint: Option<String>,
}

impl RenameThreadModal {
    pub fn new(env_id: String, thread_id: String, current_title: &str) -> Self {
        let mut input = TextArea::default();
        input.set_cursor_line_style(Style::default());
        input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        input.insert_str(one_line(current_title));
        input.move_cursor(CursorMove::End);
        Self {
            env_id,
            thread_id,
            input,
            error_hint: None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => ModalOutcome::Cancel,
            KeyCode::Char('c') if ctrl => ModalOutcome::Cancel,
            KeyCode::Enter => {
                let title = self.input.lines().join(" ").trim().to_owned();
                if title.is_empty() {
                    self.error_hint = Some("Title cannot be empty.".into());
                    ModalOutcome::Continue
                } else {
                    ModalOutcome::Submit(ModalResult::Rename {
                        env_id: self.env_id.clone(),
                        thread_id: self.thread_id.clone(),
                        title,
                    })
                }
            }
            _ => {
                self.input.input(key);
                self.error_hint = None;
                ModalOutcome::Continue
            }
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(" Rename Thread ", theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 10 {
            return;
        }
        let [label_area, input_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(inner);

        frame.render_widget(Paragraph::new("New title:").style(theme.dim()), label_area);
        frame.render_widget(&self.input, input_area);
        let hint = self
            .error_hint
            .as_deref()
            .unwrap_or("Enter save · Esc cancel");
        let style = if self.error_hint.is_some() {
            theme.error()
        } else {
            theme.dim()
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(style),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 7. Archive / Delete confirmation modal
// ---------------------------------------------------------------------------

pub struct ArchiveDeleteModal {
    pub env_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub running_jobs: Vec<String>,
    pub delete_permanently: bool,
    pub remove_clean_worktree: bool,
}

impl ArchiveDeleteModal {
    pub fn new(
        env_id: String,
        thread_id: String,
        thread_title: String,
        running_jobs: Vec<String>,
    ) -> Self {
        Self {
            env_id,
            thread_id,
            thread_title,
            running_jobs,
            delete_permanently: false,
            // Explicitly unchecked by default per worktree safety policy.
            remove_clean_worktree: false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => ModalOutcome::Cancel,
            KeyCode::Char('c') if ctrl => ModalOutcome::Cancel,
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                self.delete_permanently = !self.delete_permanently;
                ModalOutcome::Continue
            }
            KeyCode::Char('a') => {
                self.delete_permanently = false;
                ModalOutcome::Continue
            }
            KeyCode::Char('d') => {
                self.delete_permanently = true;
                ModalOutcome::Continue
            }
            KeyCode::Char(' ') | KeyCode::Char('w') => {
                self.remove_clean_worktree = !self.remove_clean_worktree;
                ModalOutcome::Continue
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                ModalOutcome::Submit(ModalResult::ArchiveDelete {
                    env_id: self.env_id.clone(),
                    thread_id: self.thread_id.clone(),
                    delete: self.delete_permanently,
                    remove_clean_worktree: self.remove_clean_worktree,
                })
            }
            _ => ModalOutcome::Continue,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, area: Rect) -> ModalOutcome {
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let inner = Rect::new(
                area.x + 2,
                area.y + 1,
                area.width.saturating_sub(4),
                area.height.saturating_sub(2),
            );
            if rect_contains(inner, mouse.column, mouse.row) {
                let rel_y = mouse.row - inner.y;
                let job_rows = if self.running_jobs.is_empty() {
                    0
                } else {
                    self.running_jobs.len().min(4) as u16 + 2
                };
                if rel_y == 2 + job_rows {
                    self.delete_permanently = !self.delete_permanently;
                } else if rel_y == 4 + job_rows {
                    self.remove_clean_worktree = !self.remove_clean_worktree;
                }
            }
        }
        ModalOutcome::Continue
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let border_style = if self.running_jobs.is_empty() {
            theme.warning()
        } else {
            theme.error()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(border_style)
            .title(Span::styled(
                " Archive / Delete Thread ",
                theme.warning_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 5 || inner.width < 16 {
            return;
        }
        let w = inner.width as usize;

        let mut lines = vec![
            Line::from(vec![
                Span::styled("Thread: ", theme.dim()),
                Span::styled(one_line(&self.thread_title), theme.bold()),
            ]),
            Line::raw(""),
        ];

        if !self.running_jobs.is_empty() {
            lines.push(Line::styled(
                format!(
                    "! Warning: {} active Companion shell job(s) running:",
                    self.running_jobs.len()
                ),
                theme.error(),
            ));
            for job in self.running_jobs.iter().take(4) {
                lines.push(Line::styled(
                    truncate_to_width(&format!("  • {job}"), w),
                    theme.warning(),
                ));
            }
            lines.push(Line::raw(""));
        }

        let archive_style = if !self.delete_permanently {
            theme.selected()
        } else {
            theme.dim()
        };
        let delete_style = if self.delete_permanently {
            theme.error().add_modifier(Modifier::REVERSED)
        } else {
            theme.dim()
        };
        lines.push(Line::from(vec![
            Span::styled("Action: ", theme.dim()),
            Span::styled(" [Archive] ", archive_style),
            Span::raw("  "),
            Span::styled(" [Delete permanently] ", delete_style),
        ]));
        lines.push(Line::raw(""));

        let check = if self.remove_clean_worktree { "x" } else { " " };
        lines.push(Line::from(vec![
            Span::styled(format!("[{check}] "), theme.accent_bold()),
            Span::raw("Remove clean git worktree"),
        ]));
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            truncate_to_width(
                "Tab/a/d mode · Space toggle worktree · Enter confirm · Esc cancel",
                w,
            ),
            theme.dim(),
        ));

        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

// ---------------------------------------------------------------------------
// 8. Command Palette (Ctrl+P)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct PaletteEntry {
    action: PaletteAction,
    label: &'static str,
    shortcut: &'static str,
}

pub struct CommandPaletteModal {
    entries: Vec<PaletteEntry>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
}

impl Default for CommandPaletteModal {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandPaletteModal {
    pub fn new() -> Self {
        let entries = vec![
            PaletteEntry {
                action: PaletteAction::NewThread,
                label: "New thread (/new)",
                shortcut: "/new",
            },
            PaletteEntry {
                action: PaletteAction::SwitchThread,
                label: "Switch thread",
                shortcut: "Ctrl+T",
            },
            PaletteEntry {
                action: PaletteAction::SelectModel,
                label: "Model & provider options",
                shortcut: "/model",
            },
            PaletteEntry {
                action: PaletteAction::SelectSkill,
                label: "Insert skill ($skill)",
                shortcut: "/skills",
            },
            PaletteEntry {
                action: PaletteAction::SwitchProject,
                label: "Switch project",
                shortcut: "/project",
            },
            PaletteEntry {
                action: PaletteAction::RegisterCwd,
                label: "Register current directory",
                shortcut: "/add-project",
            },
            PaletteEntry {
                action: PaletteAction::OpenShell,
                label: "Open Companion shell",
                shortcut: "t",
            },
            PaletteEntry {
                action: PaletteAction::OpenActivitySplit,
                label: "Open Activity split pane",
                shortcut: "Ctrl+O",
            },
            PaletteEntry {
                action: PaletteAction::RenameThread,
                label: "Rename focused thread",
                shortcut: "r",
            },
            PaletteEntry {
                action: PaletteAction::ArchiveDeleteThread,
                label: "Archive or delete thread",
                shortcut: "x",
            },
            PaletteEntry {
                action: PaletteAction::CopyLastReply,
                label: "Copy last assistant reply",
                shortcut: "y",
            },
            PaletteEntry {
                action: PaletteAction::NextBlocked,
                label: "Jump to next blocked thread",
                shortcut: "b",
            },
            PaletteEntry {
                action: PaletteAction::ReopenRequests,
                label: "Reopen pending approval/question",
                shortcut: "/requests",
            },
            PaletteEntry {
                action: PaletteAction::ResumeQueue,
                label: "Resume held follow-up queue",
                shortcut: "",
            },
            PaletteEntry {
                action: PaletteAction::RefreshTranscript,
                label: "Refresh transcript",
                shortcut: "/refresh",
            },
            PaletteEntry {
                action: PaletteAction::InterruptTurn,
                label: "Stop active turn",
                shortcut: "/stop",
            },
            PaletteEntry {
                action: PaletteAction::ToggleMouse,
                label: "Toggle mouse capture",
                shortcut: "",
            },
            PaletteEntry {
                action: PaletteAction::ShowHelp,
                label: "Help & keybindings",
                shortcut: "/help",
            },
            PaletteEntry {
                action: PaletteAction::Quit,
                label: "Quit pane",
                shortcut: "Ctrl+D",
            },
        ];
        let filtered = (0..entries.len()).collect();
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
            .filter_map(|(idx, e)| {
                let hay = format!("{} {}", e.label, e.shortcut);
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
                }
                ModalOutcome::Continue
            }
            KeyCode::Down => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1) % self.filtered.len();
                }
                ModalOutcome::Continue
            }
            KeyCode::Enter => {
                let Some(&idx) = self.filtered.get(self.selected) else {
                    return ModalOutcome::Cancel;
                };
                ModalOutcome::Submit(ModalResult::Palette(self.entries[idx].action))
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
                ModalOutcome::Continue
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
            .title(Span::styled(" Command Palette ", theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 12 {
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
                Span::styled("> ", theme.accent_bold()),
                Span::raw(&self.filter),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let lines: Vec<Line<'static>> = if self.filtered.is_empty() {
            vec![Line::styled("  No matching commands", theme.dim())]
        } else {
            self.filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
                .map(|(pos, &idx)| {
                    let e = &self.entries[idx];
                    let active = pos == self.selected;
                    let marker = if active { "› " } else { "  " };
                    let text = if e.shortcut.is_empty() {
                        format!("{marker}{}", e.label)
                    } else {
                        let left_w = w.saturating_sub(display_width(e.shortcut) + 3);
                        let left = truncate_to_width(&format!("{marker}{}", e.label), left_w);
                        let pad =
                            w.saturating_sub(display_width(&left) + display_width(e.shortcut));
                        format!("{left}{}{}", " ".repeat(pad.max(1)), e.shortcut)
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
                "↑↓ select · Enter run · Esc close",
                hint_area.width as usize,
            ))
            .style(theme.dim()),
            hint_area,
        );
    }
}

// ---------------------------------------------------------------------------
// 9. Help modal
// ---------------------------------------------------------------------------

pub struct HelpModal;

impl HelpModal {
    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => ModalOutcome::Cancel,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                ModalOutcome::Cancel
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
                " Penguins Keyboard Shortcuts ",
                theme.accent_bold(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let lines = vec![
            Line::styled("Composer", theme.bold()),
            Line::raw("  Enter send · Shift/Alt+Enter or Ctrl+J newline · ↑↓ history"),
            Line::raw("  / slash commands · @ workspace files · $ skills · Ctrl+P palette"),
            Line::raw("  /new fast-path pills: Shift+Tab focus pills, ←→/Enter configure"),
            Line::raw(""),
            Line::styled("Transcript", theme.bold()),
            Line::raw("  PgUp/PgDn or wheel scroll · g top · G bottom (auto-tail)"),
            Line::raw("  Alt+↑ or click transcript to focus · j/k move · Enter/o expand"),
            Line::raw("  y copy focused message / code block / last assistant reply"),
            Line::raw("  Ctrl+O activity split · Ctrl+T threads · Esc defer/interrupt"),
            Line::raw(""),
            Line::styled("Press Esc or Enter to close", theme.dim()),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

// ---------------------------------------------------------------------------
// 10. Pending Approval / Question inline card (ADR-0003)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum RequestCardOutcome {
    Continue,
    Submit(Response),
    Retry,
    Defer,
}

pub enum PendingRequestCard {
    Approval {
        request_id: String,
        title: String,
        prompt: Option<String>,
        reason: Option<String>,
        options: Vec<Decision>,
        selected: usize,
    },
    Question {
        request_id: String,
        questions: Vec<Question>,
        step: usize,
        answers: Map<String, Value>,
        selected: usize,
        checked: Vec<bool>,
        custom_mode: bool,
        custom_input: Box<TextArea<'static>>,
        error_hint: Option<String>,
    },
    Retry {
        request_id: String,
        summary: String,
        reason: String,
        selected: usize,
    },
}

impl PendingRequestCard {
    pub fn from_request(request: &Request) -> Self {
        match request {
            Request::ApprovalRequest {
                id,
                kind,
                prompt,
                reason,
                options,
            } => Self::Approval {
                request_id: id.clone(),
                title: format!(" Approval required · {} ", one_line(kind)),
                prompt: prompt.clone(),
                reason: reason.clone(),
                options: options
                    .clone()
                    .filter(|o| !o.is_empty())
                    .unwrap_or_else(default_decisions),
                selected: 0,
            },
            Request::UserInputRequest { id, questions } => {
                let mut card = Self::Question {
                    request_id: id.clone(),
                    questions: questions.clone(),
                    step: 0,
                    answers: Map::new(),
                    selected: 0,
                    checked: Vec::new(),
                    custom_mode: false,
                    custom_input: Box::new(TextArea::default()),
                    error_hint: None,
                };
                card.reset_question_step();
                card
            }
        }
    }

    pub fn retry(request: &Request, reason: String) -> Self {
        Self::Retry {
            request_id: request.id().to_owned(),
            summary: request.summary(),
            reason,
            selected: 1,
        }
    }

    pub fn request_id(&self) -> &str {
        match self {
            Self::Approval { request_id, .. }
            | Self::Question { request_id, .. }
            | Self::Retry { request_id, .. } => request_id,
        }
    }

    fn reset_question_step(&mut self) {
        let Self::Question {
            questions,
            step,
            selected,
            checked,
            custom_mode,
            custom_input,
            error_hint,
            ..
        } = self
        else {
            return;
        };
        *selected = 0;
        *error_hint = None;
        **custom_input = TextArea::default();
        custom_input.set_cursor_line_style(Style::default());
        custom_input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let Some(q) = questions.get(*step).cloned() else {
            checked.clear();
            *custom_mode = false;
            return;
        };
        *checked = vec![false; q.options.len()];
        if let Some(initial) = &q.initial_answer {
            if let Some(pos) = q
                .options
                .iter()
                .position(|c| c.value.as_deref() == Some(initial) || &c.label == initial)
            {
                *selected = pos;
                if q.multi_select {
                    checked[pos] = true;
                }
            } else {
                custom_input.insert_str(terminal_text(initial));
                custom_input.move_cursor(CursorMove::End);
            }
        }
        *custom_mode = q.options.is_empty();
    }

    pub fn desired_height(&self, width: u16, max_height: u16) -> u16 {
        let inner_w = width.saturating_sub(4).max(16) as usize;
        let rows = match self {
            Self::Approval {
                prompt,
                reason,
                options,
                selected,
                ..
            } => {
                let mut detail_rows = 0usize;
                for text in [prompt, reason].into_iter().flatten() {
                    for line in terminal_text(text).split('\n') {
                        detail_rows += textwrap::wrap(line, inner_w).len().max(1);
                    }
                }
                if detail_rows > 0 {
                    detail_rows += 1;
                }
                let warn = usize::from(
                    options
                        .get(*selected)
                        .and_then(|o| o.warning.as_ref())
                        .is_some(),
                );
                2 + detail_rows + options.len() + warn + 1
            }
            Self::Question {
                questions,
                step,
                custom_mode,
                error_hint,
                ..
            } => {
                let Some(q) = questions.get(*step) else {
                    return 5;
                };
                let q_rows: usize = terminal_text(&q.question)
                    .split('\n')
                    .map(|l| textwrap::wrap(l, inner_w).len().max(1))
                    .sum();
                let body = if *custom_mode {
                    2
                } else {
                    (q.options.len() + usize::from(allows_custom(q))).min(8)
                };
                2 + q_rows + 1 + body + usize::from(error_hint.is_some()) + 1
            }
            Self::Retry {
                summary, reason, ..
            } => {
                let s_rows = textwrap::wrap(&one_line(summary), inner_w).len().max(1);
                let r_rows = textwrap::wrap(&one_line(reason), inner_w).len().max(1);
                2 + s_rows + r_rows + 4
            }
        };
        (rows as u16).clamp(5, max_height.max(5))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> RequestCardOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);

        match self {
            Self::Approval {
                options, selected, ..
            } => match key.code {
                KeyCode::Esc => RequestCardOutcome::Defer,
                KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
                KeyCode::Up | KeyCode::Char('k') if !alt_or_ctrl => {
                    if !options.is_empty() {
                        *selected = if *selected == 0 {
                            options.len() - 1
                        } else {
                            *selected - 1
                        };
                    }
                    RequestCardOutcome::Continue
                }
                KeyCode::Down | KeyCode::Char('j') if !alt_or_ctrl => {
                    if !options.is_empty() {
                        *selected = (*selected + 1) % options.len();
                    }
                    RequestCardOutcome::Continue
                }
                KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl => {
                    let idx = (d as usize) - ('1' as usize);
                    if let Some(opt) = options.get(idx) {
                        RequestCardOutcome::Submit(Response::Decision(opt.decision.clone()))
                    } else {
                        RequestCardOutcome::Continue
                    }
                }
                KeyCode::Enter => options
                    .get(*selected)
                    .map(|opt| RequestCardOutcome::Submit(Response::Decision(opt.decision.clone())))
                    .unwrap_or(RequestCardOutcome::Defer),
                _ => RequestCardOutcome::Continue,
            },
            Self::Retry { selected, .. } => match key.code {
                KeyCode::Esc => RequestCardOutcome::Defer,
                KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('k')
                    if !alt_or_ctrl =>
                {
                    *selected = 1 - *selected;
                    RequestCardOutcome::Continue
                }
                KeyCode::Char('1') => RequestCardOutcome::Defer,
                KeyCode::Char('2') => RequestCardOutcome::Retry,
                KeyCode::Enter => {
                    if *selected == 1 {
                        RequestCardOutcome::Retry
                    } else {
                        RequestCardOutcome::Defer
                    }
                }
                _ => RequestCardOutcome::Continue,
            },
            Self::Question { .. } => self.handle_question_key(key),
        }
    }

    fn handle_question_key(&mut self, key: KeyEvent) -> RequestCardOutcome {
        let Self::Question {
            questions,
            step,
            answers,
            selected,
            checked,
            custom_mode,
            custom_input,
            error_hint,
            ..
        } = self
        else {
            return RequestCardOutcome::Continue;
        };
        let Some(q) = questions.get(*step).cloned() else {
            return RequestCardOutcome::Defer;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);

        if *custom_mode {
            match key.code {
                KeyCode::Esc => {
                    if !q.options.is_empty() {
                        *custom_mode = false;
                        *error_hint = None;
                        return RequestCardOutcome::Continue;
                    }
                    return RequestCardOutcome::Defer;
                }
                KeyCode::Char('c') if ctrl => return RequestCardOutcome::Defer,
                KeyCode::Enter => {
                    let raw = custom_input.lines().join("\n");
                    if let Some(val) = q.answer(&raw) {
                        answers.insert(q.id.clone(), val);
                        if *step + 1 < questions.len() {
                            *step += 1;
                            self.reset_question_step();
                            return RequestCardOutcome::Continue;
                        }
                        let completed = std::mem::take(answers);
                        return RequestCardOutcome::Submit(Response::Answers(completed));
                    }
                    *error_hint = Some("Enter an answer before submitting.".into());
                    return RequestCardOutcome::Continue;
                }
                _ => {
                    custom_input.input(key);
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
            }
        }

        let total_rows = q.options.len() + usize::from(allows_custom(&q));
        let custom_idx = allows_custom(&q).then_some(q.options.len());

        match key.code {
            KeyCode::Esc => RequestCardOutcome::Defer,
            KeyCode::Char('c') if ctrl => RequestCardOutcome::Defer,
            KeyCode::Up | KeyCode::Char('k') if !alt_or_ctrl => {
                if total_rows > 0 {
                    *selected = if *selected == 0 {
                        total_rows - 1
                    } else {
                        *selected - 1
                    };
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Down | KeyCode::Char('j') if !alt_or_ctrl => {
                if total_rows > 0 {
                    *selected = (*selected + 1) % total_rows;
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Char(' ') if q.multi_select && *selected < q.options.len() => {
                checked[*selected] = !checked[*selected];
                *error_hint = None;
                RequestCardOutcome::Continue
            }
            KeyCode::Char(d @ '1'..='9') if !alt_or_ctrl && !q.multi_select => {
                let idx = (d as usize) - ('1' as usize);
                if Some(idx) == custom_idx {
                    *selected = idx;
                    *custom_mode = true;
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
                if let Some(choice) = q.options.get(idx) {
                    let val = json!(choice_value(choice));
                    answers.insert(q.id.clone(), val);
                    if *step + 1 < questions.len() {
                        *step += 1;
                        self.reset_question_step();
                        return RequestCardOutcome::Continue;
                    }
                    let completed = std::mem::take(answers);
                    return RequestCardOutcome::Submit(Response::Answers(completed));
                }
                RequestCardOutcome::Continue
            }
            KeyCode::Enter => {
                if Some(*selected) == custom_idx {
                    *custom_mode = true;
                    *error_hint = None;
                    return RequestCardOutcome::Continue;
                }
                let val = if q.multi_select {
                    let chosen: Vec<&str> = q
                        .options
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| {
                            checked
                                .get(i)
                                .copied()
                                .filter(|&v| v)
                                .map(|_| choice_value(c))
                        })
                        .collect();
                    if chosen.is_empty() && q.required == Some(true) {
                        *error_hint = Some("Press Space to select at least one option.".into());
                        return RequestCardOutcome::Continue;
                    }
                    json!(chosen)
                } else if let Some(choice) = q.options.get(*selected) {
                    json!(choice_value(choice))
                } else {
                    return RequestCardOutcome::Continue;
                };
                answers.insert(q.id.clone(), val);
                if *step + 1 < questions.len() {
                    *step += 1;
                    self.reset_question_step();
                    return RequestCardOutcome::Continue;
                }
                let completed = std::mem::take(answers);
                RequestCardOutcome::Submit(Response::Answers(completed))
            }
            _ => RequestCardOutcome::Continue,
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        frame.render_widget(Clear, area);
        match self {
            Self::Approval {
                title,
                prompt,
                reason,
                options,
                selected,
                ..
            } => {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .border_style(theme.warning())
                    .title(Span::styled(title.as_str(), theme.warning_bold()));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                if inner.height == 0 || inner.width == 0 {
                    return;
                }
                let [body_area, hint_area] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
                let mut lines = Vec::new();
                for text in [prompt, reason].into_iter().flatten() {
                    for row in terminal_text(text).split('\n') {
                        lines.push(Line::raw(row.to_owned()));
                    }
                }
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                for (idx, opt) in options.iter().enumerate() {
                    let active = idx == *selected;
                    let marker = if active { "›" } else { " " };
                    let style = if active {
                        theme.selected()
                    } else {
                        Style::default()
                    };
                    lines.push(Line::styled(
                        format!("{marker} {}. {}", idx + 1, one_line(&opt.label)),
                        style,
                    ));
                }
                if let Some(warning) = options.get(*selected).and_then(|o| o.warning.as_ref()) {
                    lines.push(Line::from(vec![
                        Span::styled("! ", theme.warning_bold()),
                        Span::styled(one_line(warning), theme.warning()),
                    ]));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
                let hint = format!(
                    "↑↓ select · 1-{} choose · Enter confirm · Esc defer (draft kept)",
                    options.len().min(9)
                );
                frame.render_widget(
                    Paragraph::new(truncate_to_width(&hint, hint_area.width as usize))
                        .style(theme.dim()),
                    hint_area,
                );
            }
            Self::Question {
                questions,
                step,
                selected,
                checked,
                custom_mode,
                custom_input,
                error_hint,
                ..
            } => {
                let Some(q) = questions.get(*step) else {
                    return;
                };
                let title = format!(
                    " Question {}/{} · {} ",
                    step + 1,
                    questions.len(),
                    one_line(&q.header)
                );
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .border_style(theme.accent())
                    .title(Span::styled(title, theme.accent_bold()));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                if inner.height < 3 || inner.width == 0 {
                    return;
                }
                let q_rows: usize = terminal_text(&q.question)
                    .split('\n')
                    .map(|l| textwrap::wrap(l, inner.width.max(8) as usize).len().max(1))
                    .sum();
                let q_h = (q_rows as u16).min(inner.height.saturating_sub(2)).max(1);
                let [q_area, body_area, hint_area] = Layout::vertical([
                    Constraint::Length(q_h),
                    Constraint::Min(1),
                    Constraint::Length(1),
                ])
                .areas(inner);

                frame.render_widget(
                    Paragraph::new(terminal_text(&q.question)).wrap(Wrap { trim: false }),
                    q_area,
                );

                if *custom_mode {
                    frame.render_widget(custom_input.as_ref(), body_area);
                } else {
                    let mut lines = Vec::new();
                    for (idx, choice) in q.options.iter().enumerate() {
                        let active = idx == *selected;
                        let marker = if active { "› " } else { "  " };
                        let check = if q.multi_select {
                            if checked.get(idx).copied().unwrap_or(false) {
                                "[x] "
                            } else {
                                "[ ] "
                            }
                        } else {
                            ""
                        };
                        let text = if choice.description.is_empty() {
                            format!("{marker}{check}{}. {}", idx + 1, one_line(&choice.label))
                        } else {
                            format!(
                                "{marker}{check}{}. {} — {}",
                                idx + 1,
                                one_line(&choice.label),
                                one_line(&choice.description)
                            )
                        };
                        let style = if active {
                            theme.selected()
                        } else {
                            Style::default()
                        };
                        lines.push(Line::styled(
                            truncate_to_width(&text, body_area.width as usize),
                            style,
                        ));
                    }
                    if allows_custom(q) {
                        let idx = q.options.len();
                        let active = *selected == idx;
                        let marker = if active { "› " } else { "  " };
                        let style = if active {
                            theme.selected()
                        } else {
                            theme.dim()
                        };
                        lines.push(Line::styled(
                            format!("{marker}{}. Other (type custom answer)", idx + 1),
                            style,
                        ));
                    }
                    frame.render_widget(Paragraph::new(lines), body_area);
                }

                let default_hint = if *custom_mode {
                    "Type answer · Enter submit · Esc back/defer (draft kept)"
                } else if q.multi_select {
                    "↑↓ move · Space toggle · Enter submit · Esc defer (draft kept)"
                } else {
                    "↑↓/1-9 choose · Enter confirm · Esc defer (draft kept)"
                };
                let hint_text = error_hint.as_deref().unwrap_or(default_hint);
                let hint_style = if error_hint.is_some() {
                    theme.error()
                } else {
                    theme.dim()
                };
                frame.render_widget(
                    Paragraph::new(truncate_to_width(hint_text, hint_area.width as usize))
                        .style(hint_style),
                    hint_area,
                );
            }
            Self::Retry {
                summary,
                reason,
                selected,
                ..
            } => {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .padding(Padding::horizontal(1))
                    .border_style(theme.warning())
                    .title(Span::styled(" Retry Response ", theme.warning_bold()));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                if inner.height < 3 || inner.width == 0 {
                    return;
                }
                let mut lines = vec![
                    Line::raw(one_line(summary)),
                    Line::styled(one_line(reason), theme.error()),
                    Line::raw(""),
                ];
                for (idx, label) in ["1. Return to draft", "2. Retry saved response"]
                    .iter()
                    .enumerate()
                {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let style = if active {
                        theme.selected()
                    } else {
                        Style::default()
                    };
                    lines.push(Line::styled(format!("{marker}{label}"), style));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
        }
    }
}

fn allows_custom(q: &Question) -> bool {
    q.allow_custom_answer != Some(false)
}

fn choice_value(choice: &Choice) -> &str {
    choice.value.as_deref().unwrap_or(&choice.label)
}
