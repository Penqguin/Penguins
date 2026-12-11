use super::{
    ListKeyAction, ModalOutcome, ModalResult, PaletteAction, clean_filter_text, fuzzy_rank,
    handle_filter_list_key, rect_contains,
};
use crate::one_line;
use crate::theme::{Theme, display_width, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};
use ratatui_textarea::{CursorMove, TextArea};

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
                let title = one_line(&self.input.lines().join(" "));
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
                    truncate_to_width(&format!("  • {}", one_line(job)), w),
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
                ModalOutcome::Submit(ModalResult::Palette(self.entries[idx].action))
            }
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
                Span::raw(clean_filter_text(&self.filter)),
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
