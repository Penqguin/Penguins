use super::completion::CompletionPopup;
use super::{ComposerFocus, ComposerState, PillHitboxes, QueueChipHitbox};
use crate::files::FileIndex;
use crate::models::format_model_selection;
use crate::one_line;
use crate::protocol::{ModelCatalogEntry, QueuedMessage, WorkspaceTarget};
use crate::skills::SkillIndex;
use crate::theme::{Theme, display_width, truncate_to_width};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

impl CompletionPopup {
    pub(super) fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let count = area.height as usize;
        if count == 0 || area.width == 0 || self.is_empty() {
            return;
        }
        let sel = self.selected_idx();
        let start = sel.saturating_sub(count.saturating_sub(1));
        let w = area.width as usize;

        let lines: Vec<Line<'static>> = match self {
            Self::None => Vec::new(),
            Self::Commands { entries, selected } => entries
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, entry)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let usage = entry.usage();
                    if active {
                        let text = format!("{marker}{usage:<18} {}", entry.help);
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        let cmd_col = format!("{usage:<18}");
                        let help_max = w.saturating_sub(display_width(&cmd_col) + 3);
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(cmd_col, theme.accent()),
                            Span::raw(" "),
                            Span::styled(truncate_to_width(entry.help, help_max), theme.dim()),
                        ])
                    }
                })
                .collect(),
            Self::Files {
                paths, selected, ..
            } => paths
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, path)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let text = format!("{marker}{}", one_line(path));
                    if active {
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(
                                truncate_to_width(&one_line(path), w.saturating_sub(2)),
                                theme.accent(),
                            ),
                        ])
                    }
                })
                .collect(),
            Self::Skills {
                skills, selected, ..
            } => skills
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(idx, skill)| {
                    let active = idx == *selected;
                    let marker = if active { "› " } else { "  " };
                    let tag = if skill.scope == "repo" { " [repo]" } else { "" };
                    let name_col = format!("${}{tag}", one_line(&skill.name));
                    let description = one_line(&skill.description);
                    if active {
                        let text = if description.is_empty() {
                            format!("{marker}{name_col}")
                        } else {
                            format!("{marker}{name_col:<22} {description}")
                        };
                        Line::styled(truncate_to_width(&text, w), theme.selected())
                    } else {
                        let padded = format!("{name_col:<22}");
                        let desc_max = w.saturating_sub(display_width(&padded) + 3);
                        Line::from(vec![
                            Span::raw(marker),
                            Span::styled(padded, theme.accent()),
                            Span::raw(" "),
                            Span::styled(truncate_to_width(&description, desc_max), theme.dim()),
                        ])
                    }
                })
                .collect(),
        };

        frame.render_widget(Paragraph::new(lines), area);
    }
}

impl ComposerState {
    pub fn desired_height(
        &self,
        width: u16,
        project_open: bool,
        project_root: &str,
        queued: &[QueuedMessage],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> u16 {
        let popup = self.build_popup(project_open, files, skills);
        let queue_h = u16::from(!queued.is_empty());
        let pills_h = if self.new_thread_mode { 2u16 } else { 0u16 };
        let edit_banner_h = u16::from(self.editing_queued_id.is_some());
        let editor_h = self.composer.visual_lines(width.saturating_sub(4));
        let _ = project_root;
        // queue + edit_banner + border (2) + editor_h + pills + popup + hint (1)
        queue_h + edit_banner_h + 2 + editor_h + pills_h + popup.row_count() as u16 + 1
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        focused: bool,
        project_open: bool,
        queued: &[QueuedMessage],
        models: &[ModelCatalogEntry],
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let popup = self.build_popup(project_open, files, skills);
        let queue_h = u16::from(!queued.is_empty());
        let edit_h = u16::from(self.editing_queued_id.is_some());
        let pills_h = if self.new_thread_mode { 2u16 } else { 0u16 };
        let popup_h = popup.row_count() as u16;
        let hint_h = 1u16;

        let fixed_other = queue_h + edit_h + pills_h + popup_h + hint_h;
        let box_h = area
            .height
            .saturating_sub(fixed_other)
            .max(3.min(area.height));
        let [
            queue_area,
            edit_area,
            box_area,
            pills_area,
            popup_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(queue_h),
            Constraint::Length(edit_h),
            Constraint::Length(box_h),
            Constraint::Length(pills_h),
            Constraint::Length(popup_h),
            Constraint::Length(hint_h),
        ])
        .areas(area);

        if queue_h > 0 {
            self.render_queue_strip(queue_area, frame, theme, queued);
        } else {
            self.queue_hitboxes.clear();
        }

        if edit_h > 0 {
            let banner = Paragraph::new(Line::from(vec![
                Span::styled("Editing queued follow-up ", theme.warning_bold()),
                Span::styled("· Enter save · Esc cancel", theme.dim()),
            ]));
            frame.render_widget(banner, edit_area);
        }

        let border_style = if focused && matches!(self.focus, ComposerFocus::Input) {
            theme.accent()
        } else {
            theme.border()
        };
        let title = if self.new_thread_mode {
            if self.new_options.is_side_chat {
                " New Side Chat Composer "
            } else {
                " New Chat Composer "
            }
        } else if self.editing_queued_id.is_some() {
            " Edit Queued Follow-up "
        } else {
            " Composer "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(Span::styled(title, theme.dim()));
        let editor_inner = block.inner(box_area);
        self.editor_area = box_area;
        frame.render_widget(block, box_area);
        if editor_inner.height > 0 && editor_inner.width > 0 {
            frame.render_widget(&self.composer.0, editor_inner);
        }

        if pills_h > 0 {
            self.render_pills(pills_area, frame, theme, models);
        } else {
            self.pill_hitboxes = PillHitboxes::default();
        }

        if popup_h > 0 {
            popup.render(popup_area, frame, theme);
        }

        let s = &self.shortcuts;
        let hint = if self.new_thread_mode {
            if self.new_options.is_side_chat {
                format!(
                    "Enter start Side chat · Shift+Tab model/reasoning · {} parent · {} hide",
                    s.focus_left, s.side_chat
                )
            } else {
                format!(
                    "Enter start chat · Shift+Tab selectors · {} sidebar · {} side · {} tree",
                    s.sidebar, s.side_chat, s.tree
                )
            }
        } else {
            format!(
                "Enter send · {} sidebar · {} side · {} new side · {} threads · {} tree",
                s.sidebar, s.side_chat, s.new_side_chat, s.threads, s.tree
            )
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(&hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }

    fn render_queue_strip(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        queued: &[QueuedMessage],
    ) {
        self.queue_hitboxes.clear();
        let has_held = queued.iter().any(|q| q.held);
        let focused_idx = match self.focus {
            ComposerFocus::Queue(i) => Some(i),
            _ => None,
        };

        let mut spans: Vec<Span<'static>> = vec![Span::styled("Queued: ", theme.dim())];
        let mut x_cursor = area.x + display_width("Queued: ") as u16;
        let max_x = area.x + area.width;

        for (idx, msg) in queued.iter().enumerate() {
            if x_cursor >= max_x {
                break;
            }
            let preview = truncate_to_width(&one_line(&msg.text), 18);
            let held_tag = if msg.held { " (held)" } else { "" };
            let label = format!(" #{}: \"{preview}\"{held_tag} ", idx + 1);
            let cancel_label = "[×]";
            let chip_style = if focused_idx == Some(idx) {
                theme.selected()
            } else if msg.held {
                theme.warning()
            } else {
                theme.accent()
            };
            let label_w = display_width(&label) as u16;
            let cancel_w = display_width(cancel_label) as u16;

            let chip_rect = Rect::new(
                x_cursor,
                area.y,
                label_w.min(max_x.saturating_sub(x_cursor)),
                1,
            );
            let cancel_x = x_cursor.saturating_add(label_w);
            let cancel_rect = Rect::new(
                cancel_x,
                area.y,
                cancel_w.min(max_x.saturating_sub(cancel_x)),
                1,
            );

            self.queue_hitboxes.push(QueueChipHitbox {
                area: chip_rect,
                cancel_area: cancel_rect,
                message_id: Some(msg.id.clone()),
                is_resume: false,
            });

            spans.push(Span::styled(label, chip_style));
            spans.push(Span::styled(cancel_label, theme.error()));
            spans.push(Span::raw(" "));
            x_cursor = cancel_x.saturating_add(cancel_w).saturating_add(1);
        }

        if has_held && x_cursor < max_x {
            let resume_label = "[▶ Resume queue]";
            let w = display_width(resume_label) as u16;
            let rect = Rect::new(x_cursor, area.y, w.min(max_x.saturating_sub(x_cursor)), 1);
            let style = if focused_idx == Some(queued.len()) {
                theme.selected()
            } else {
                theme.success()
            };
            self.queue_hitboxes.push(QueueChipHitbox {
                area: rect,
                cancel_area: Rect::default(),
                message_id: None,
                is_resume: true,
            });
            spans.push(Span::styled(resume_label, style));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_pills(
        &mut self,
        area: Rect,
        frame: &mut Frame<'_>,
        theme: Theme,
        models: &[ModelCatalogEntry],
    ) {
        let focused_pill = match self.focus {
            ComposerFocus::Pills(i) => Some(i),
            _ => None,
        };

        let checkout_part = "checkout";
        let worktree_part = match &self.new_options.workspace {
            WorkspaceTarget::CurrentCheckout => "+worktree".to_owned(),
            WorkspaceTarget::NewWorktree {
                base_ref,
                branch_name: Some(name),
            } => format!("+worktree {base_ref}→{name}"),
            WorkspaceTarget::NewWorktree {
                base_ref,
                branch_name: None,
            } => format!("+worktree {base_ref}"),
        };

        let worktree_part = one_line(&worktree_part);
        let model_text = self
            .new_options
            .model
            .as_ref()
            .map(|sel| one_line(&format_model_selection(sel, models)))
            .unwrap_or_else(|| "default model".to_owned());
        let runtime_text = self.new_options.runtime_mode.label();
        let interaction_text = self.new_options.interaction_mode.label();

        let is_worktree = matches!(
            self.new_options.workspace,
            WorkspaceTarget::NewWorktree { .. }
        );
        let pill0_focused = focused_pill == Some(0);
        let checkout_style = if pill0_focused && !is_worktree {
            theme.selected()
        } else if !is_worktree {
            theme.accent_bold()
        } else {
            theme.dim()
        };
        let worktree_style = if pill0_focused && is_worktree {
            theme.selected()
        } else if is_worktree {
            theme.accent_bold()
        } else {
            theme.dim()
        };

        let pill1 = format!("[{model_text}]");
        let pill2 = format!("[{runtime_text}]");
        let pill3 = format!("[{interaction_text}]");

        let project_text = self
            .new_options
            .project_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(one_line)
            .unwrap_or_else(|| "Select project".to_owned());
        let project_prefix = if self.new_options.is_side_chat {
            "parent"
        } else {
            "project"
        };
        let pill4 = format!("[{project_prefix}: {project_text}]");

        let reasoning_val = self
            .new_options
            .model
            .as_ref()
            .and_then(|sel| {
                sel.options
                    .get("reasoningEffort")
                    .or_else(|| sel.options.get("reasoning"))
                    .cloned()
            })
            .unwrap_or_else(|| "default".to_owned());
        let pill5 = format!("[reasoning: {}]", one_line(&reasoning_val));

        let branch_val = match &self.new_options.workspace {
            WorkspaceTarget::NewWorktree { base_ref, .. } => one_line(base_ref),
            WorkspaceTarget::CurrentCheckout => self
                .new_options
                .branch
                .as_deref()
                .filter(|b| !b.is_empty())
                .map(one_line)
                .unwrap_or_else(|| "current".to_owned()),
        };
        let pill6 = format!("[branch: {branch_val}]");

        let style_for = |idx: usize, active_style: Style| -> Style {
            if focused_pill == Some(idx) {
                theme.selected()
            } else {
                active_style
            }
        };

        let row0_y = area.y;
        let row1_y = area.y.saturating_add(1);
        let max_x = area.x + area.width;
        let mut x0 = area.x;
        let record_at = |x: &mut u16, y: u16, label: &str| -> Rect {
            let w = display_width(label) as u16;
            let rect = Rect::new(*x, y, w.min(max_x.saturating_sub(*x)), 1);
            *x = x.saturating_add(w);
            rect
        };

        // Row 0: `[checkout | +worktree ...] [model] [runtime] [interaction]` (preserves indices 0..=3)
        let open_bracket = "[";
        let sep = " | ";
        let close_bracket = "] ";
        let _ = record_at(&mut x0, row0_y, open_bracket);
        self.pill_hitboxes.checkout_half = record_at(&mut x0, row0_y, checkout_part);
        let _ = record_at(&mut x0, row0_y, sep);
        self.pill_hitboxes.worktree_half = record_at(&mut x0, row0_y, &worktree_part);
        let _ = record_at(&mut x0, row0_y, close_bracket);
        self.pill_hitboxes.model = record_at(&mut x0, row0_y, &pill1);
        x0 = x0.saturating_add(1);
        self.pill_hitboxes.runtime = record_at(&mut x0, row0_y, &pill2);
        x0 = x0.saturating_add(1);
        self.pill_hitboxes.interaction = record_at(&mut x0, row0_y, &pill3);

        let line0 = Line::from(vec![
            Span::styled(open_bracket, theme.border()),
            Span::styled(checkout_part, checkout_style),
            Span::styled(sep, theme.border()),
            Span::styled(worktree_part, worktree_style),
            Span::styled(close_bracket, theme.border()),
            Span::styled(pill1, style_for(1, theme.accent())),
            Span::raw(" "),
            Span::styled(pill2, style_for(2, theme.warning())),
            Span::raw(" "),
            Span::styled(pill3, style_for(3, theme.dim())),
        ]);

        if area.height >= 2 {
            // Row 1: `[project: ...] [reasoning: ...] [branch: ...]` (indices 4..=6)
            let mut x1 = area.x;
            self.pill_hitboxes.project = record_at(&mut x1, row1_y, &pill4);
            x1 = x1.saturating_add(1);
            self.pill_hitboxes.reasoning = record_at(&mut x1, row1_y, &pill5);
            x1 = x1.saturating_add(1);
            self.pill_hitboxes.branch = record_at(&mut x1, row1_y, &pill6);
            let inherited_style = if self.new_options.is_side_chat {
                theme.dim()
            } else {
                theme.accent()
            };
            let line1 = Line::from(vec![
                Span::styled(pill4, style_for(4, inherited_style)),
                Span::raw(" "),
                Span::styled(pill5, style_for(5, theme.accent())),
                Span::raw(" "),
                Span::styled(pill6, style_for(6, inherited_style)),
            ]);
            frame.render_widget(Paragraph::new(vec![line0, line1]), area);
        } else {
            self.pill_hitboxes.project = Rect::default();
            self.pill_hitboxes.reasoning = Rect::default();
            self.pill_hitboxes.branch = Rect::default();
            frame.render_widget(Paragraph::new(line0), area);
        }
    }
}
