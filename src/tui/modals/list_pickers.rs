use super::{
    ListKeyAction, ModalOutcome, ModalResult, ThreadPickerItem, clean_filter_text, fuzzy_rank,
    handle_filter_list_key,
};
use crate::one_line;
use crate::skills::Skill;
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};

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
                ModalOutcome::Submit(ModalResult::Skill(self.skills[idx].name.clone()))
            }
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
                Span::raw(clean_filter_text(&self.filter)),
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
                    let name = one_line(&s.name);
                    let scope = one_line(&s.scope);
                    let desc = one_line(&s.description);
                    let text = if desc.is_empty() {
                        format!("{marker}${name} [{scope}]")
                    } else {
                        format!("{marker}${name} [{scope}] · {desc}")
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
// 5. Thread Picker modal (Ctrl+F / /threads in standalone or single-pane)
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
                let t = &self.threads[idx];
                if t.is_side_chat
                    && let Some(parent_thread_id) = t.parent_thread_id.clone()
                {
                    ModalOutcome::Submit(ModalResult::SideChat {
                        env_id: t.env_id.clone(),
                        parent_thread_id,
                        side_chat_id: t.thread_id.clone(),
                    })
                } else {
                    ModalOutcome::Submit(ModalResult::Thread {
                        env_id: t.env_id.clone(),
                        thread_id: t.thread_id.clone(),
                    })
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
                Span::raw(clean_filter_text(&self.filter)),
            ])),
            filter_area,
        );

        let w = list_area.width as usize;
        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let num_width = self.threads.len().max(1).to_string().len();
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
                        .map(one_line)
                        .filter(|b| !b.is_empty())
                        .map(|b| format!(" ({b})"))
                        .unwrap_or_default();
                    let kind_tag = if t.is_side_chat { " [Side chat]" } else { "" };
                    let text = format!(
                        "{marker}{:>num_width$}. [{}] {}{} · {}{branch}",
                        idx + 1,
                        t.attention.label(),
                        one_line(&t.title),
                        kind_tag,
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
