use super::{ItemHitbox, PaneFocus, RenderedItem, ThreadPane};
use crate::files::{relative_path, shorten_path};
use crate::markdown;
use crate::models::format_model_selection;
use crate::protocol::{ActivityEntry, ActivityEntryKind, AttentionState, TranscriptMessage};
use crate::theme::{Theme, display_width, spinner_frame, truncate_to_width, wrap_styled_line};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use std::collections::BTreeSet;

impl ThreadPane {
    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        self.last_area = area;
        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        let project_open = self.project_id.is_some() || !self.project_root.is_empty();

        let header_h = 2u16;
        let toast_h = u16::from(self.toast().is_some());
        let request_h = self
            .request_card
            .as_ref()
            .map_or(0, |c| c.desired_height(area.width, area.height / 2));
        let composer_h = self
            .composer
            .desired_height(
                area.width,
                project_open,
                &self.project_root.clone(),
                queued,
                &mut self.file_index,
                &mut self.skill_index,
            )
            .min(area.height.saturating_sub(header_h + 2).max(4));

        let [
            header_area,
            transcript_area,
            toast_area,
            request_area,
            composer_area,
        ] = Layout::vertical([
            Constraint::Length(header_h),
            Constraint::Min(1),
            Constraint::Length(toast_h),
            Constraint::Length(request_h),
            Constraint::Length(composer_h),
        ])
        .areas(area);

        self.transcript_area = transcript_area;
        self.composer_area = composer_area;
        self.viewport_height = transcript_area.height as usize;

        self.render_header(header_area, frame);
        self.render_transcript(transcript_area, frame);

        if toast_h > 0
            && let Some(toast) = self.toast()
        {
            frame.render_widget(
                Paragraph::new(truncate_to_width(
                    &one_line(toast),
                    toast_area.width as usize,
                ))
                .style(self.theme.accent_bold()),
                toast_area,
            );
        }

        if request_h > 0
            && let Some(card) = &self.request_card
        {
            card.render(request_area, frame, self.theme);
        }

        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        self.composer.render(
            composer_area,
            frame,
            self.theme,
            self.focus == PaneFocus::Composer && self.modal.is_none(),
            project_open,
            queued,
            &self.models,
            &mut self.file_index,
            &mut self.skill_index,
        );

        if let Some(modal) = &self.modal {
            modal.render(area, frame, self.theme);
        }
    }

    fn render_header(&self, area: Rect, frame: &mut Frame<'_>) {
        if area.height == 0 {
            return;
        }
        let w = area.width as usize;
        let elapsed_ms = self.started_at.elapsed().as_millis();

        let (title, status_badge, branch, model_label, mode_label, usage_label) =
            if let Some(snap) = &self.snapshot {
                let badge = match snap.attention.state {
                    AttentionState::Blocked => {
                        Span::styled(" [BLOCKED] ", self.theme.warning_bold())
                    }
                    AttentionState::Failed => Span::styled(" [FAILED] ", self.theme.error()),
                    AttentionState::Working => Span::styled(
                        format!(" [{} working] ", spinner_frame(elapsed_ms)),
                        self.theme.accent(),
                    ),
                    AttentionState::DoneUnread => Span::styled(" [done] ", self.theme.success()),
                    AttentionState::Idle => Span::styled(" [idle] ", self.theme.dim()),
                };
                let model = snap
                    .meta
                    .model
                    .as_ref()
                    .map(|m| one_line(&format_model_selection(m, &self.models)))
                    .unwrap_or_else(|| "default".into());
                let modes = format!(
                    "{} · {}",
                    snap.meta.runtime_mode.label(),
                    snap.meta.interaction_mode.label()
                );
                let usage = snap.context_usage.map(|u| u.label()).unwrap_or_default();
                (
                    one_line(&snap.meta.title),
                    badge,
                    snap.meta.branch.clone(),
                    model,
                    modes,
                    usage,
                )
            } else if self.thread_id.is_some() {
                (
                    "Thread".to_owned(),
                    Span::styled(" [unavailable] ", self.theme.warning()),
                    None,
                    String::new(),
                    String::new(),
                    String::new(),
                )
            } else {
                let model = self
                    .composer
                    .new_options
                    .model
                    .as_ref()
                    .map(|m| one_line(&format_model_selection(m, &self.models)))
                    .unwrap_or_else(|| "default".into());
                let modes = format!(
                    "{} · {}",
                    self.composer.new_options.runtime_mode.label(),
                    self.composer.new_options.interaction_mode.label()
                );
                (
                    "New thread".to_owned(),
                    Span::styled(" [draft] ", self.theme.accent()),
                    None,
                    model,
                    modes,
                    String::new(),
                )
            };

        let mut row1 = vec![
            Span::styled("🐧 ", self.theme.bold()),
            Span::styled(title, self.theme.bold()),
            status_badge,
        ];
        if let Some(b) = branch
            && !b.is_empty()
        {
            row1.push(Span::styled(
                format!("({}) ", one_line(&b)),
                self.theme.accent(),
            ));
        }
        let dir = one_line(&shorten_path(&self.project_root));
        let row2_text = if model_label.is_empty() {
            dir
        } else if usage_label.is_empty() {
            format!("{dir} · {model_label} · {mode_label}")
        } else {
            format!("{dir} · {model_label} · {mode_label} · {usage_label}")
        };
        let lines = vec![
            Line::from(row1),
            Line::styled(truncate_to_width(&row2_text, w), self.theme.dim()),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_transcript(&mut self, area: Rect, frame: &mut Frame<'_>) {
        self.item_hitboxes.clear();
        self.new_messages_badge_area = Rect::default();
        if area.height == 0 || area.width == 0 {
            return;
        }

        let items = self.build_rendered_items();
        self.rendered_items_cache = items;

        let width = area.width.max(8) as usize;
        let mut wrapped_rows: Vec<(usize, Option<String>, Line<'static>)> = Vec::new();
        for (item_idx, item) in self.rendered_items_cache.iter().enumerate() {
            let is_focused =
                self.focus == PaneFocus::Transcript && self.focused_item_idx == Some(item_idx);
            for (line_pos, line) in item.lines.iter().enumerate() {
                let continuation = continuation_for_line(line, self.theme);
                let mut wrapped =
                    wrap_styled_line(line, width.saturating_sub(2).max(4), &continuation);
                for wline in wrapped.drain(..) {
                    let mut spans = Vec::with_capacity(wline.spans.len() + 1);
                    if is_focused {
                        spans.push(Span::styled(
                            if line_pos == 0 { "▎ " } else { "│ " },
                            self.theme.accent_bold(),
                        ));
                    }
                    spans.extend(wline.spans);
                    wrapped_rows.push((item_idx, item.activity_id.clone(), Line::from(spans)));
                }
            }
        }

        self.total_wrapped_lines = wrapped_rows.len();
        let view_h = area.height as usize;
        let max_scroll = wrapped_rows.len().saturating_sub(view_h);
        if self.scroll_from_bottom > max_scroll {
            self.scroll_from_bottom = max_scroll;
        }
        let end = wrapped_rows.len().saturating_sub(self.scroll_from_bottom);
        let start = end.saturating_sub(view_h);

        let visible_lines: Vec<Line<'static>> = wrapped_rows[start..end]
            .iter()
            .enumerate()
            .map(|(row_offset, (item_idx, act_id, line))| {
                let screen_y = area.y + row_offset as u16;
                if let Some(last) = self.item_hitboxes.last_mut()
                    && last.item_idx == *item_idx
                    && last.y_end == screen_y
                {
                    last.y_end = screen_y + 1;
                } else {
                    self.item_hitboxes.push(ItemHitbox {
                        y_start: screen_y,
                        y_end: screen_y + 1,
                        item_idx: *item_idx,
                        activity_id: act_id.clone(),
                    });
                }
                line.clone()
            })
            .collect();

        frame.render_widget(Paragraph::new(visible_lines), area);

        if self.scroll_from_bottom > 0 && self.has_new_messages {
            let badge = " ↓ New messages ";
            let bw = display_width(badge) as u16;
            if area.width >= bw {
                let bx = area.x + area.width - bw;
                let by = area.y + area.height - 1;
                let rect = Rect::new(bx, by, bw, 1);
                self.new_messages_badge_area = rect;
                frame.render_widget(Clear, rect);
                frame.render_widget(
                    Paragraph::new(Line::styled(badge, self.theme.selected())),
                    rect,
                );
            }
        }
    }

    fn build_rendered_items(&self) -> Vec<RenderedItem> {
        let Some(snap) = &self.snapshot else {
            if self.thread_id.is_some() {
                return Vec::new();
            }
            let dir = one_line(&shorten_path(&self.project_root));
            return vec![RenderedItem {
                activity_id: None,
                copy_text: String::new(),
                code_blocks: Vec::new(),
                is_assistant: false,
                lines: vec![
                    Line::raw(""),
                    Line::from(vec![
                        Span::styled("  Ready in ", self.theme.dim()),
                        Span::styled(dir, self.theme.accent()),
                    ]),
                    Line::styled(
                        "  Configure pills below with Shift+Tab or write a prompt to start a thread.",
                        self.theme.dim(),
                    ),
                ],
            }];
        };

        let mut items = Vec::new();
        let mut rendered_runs: BTreeSet<String> = BTreeSet::new();

        for msg in &snap.messages {
            if msg.role == "assistant"
                && let Some(rid) = &msg.run_id
                && rendered_runs.insert(rid.clone())
            {
                self.push_run_activity(rid, &snap.activity, &mut items);
            }
            items.push(self.render_message_item(msg));
        }

        // Trailing activity entries for active or unmatched runs.
        let mut trailing_runs: Vec<String> = Vec::new();
        for entry in &snap.activity {
            if !rendered_runs.contains(&entry.run_id) && !trailing_runs.contains(&entry.run_id) {
                trailing_runs.push(entry.run_id.clone());
            }
        }
        for rid in trailing_runs {
            rendered_runs.insert(rid.clone());
            self.push_run_activity(&rid, &snap.activity, &mut items);
        }

        if items.is_empty() {
            items.push(RenderedItem {
                activity_id: None,
                copy_text: String::new(),
                code_blocks: Vec::new(),
                is_assistant: false,
                lines: vec![
                    Line::raw(""),
                    Line::styled(
                        "  No messages yet. Type below to send a message.",
                        self.theme.dim(),
                    ),
                ],
            });
        }
        items
    }

    fn push_run_activity(
        &self,
        run_id: &str,
        activity: &[ActivityEntry],
        out: &mut Vec<RenderedItem>,
    ) {
        let mut entries: Vec<&ActivityEntry> =
            activity.iter().filter(|e| e.run_id == run_id).collect();
        entries.sort_by_key(|e| e.ordinal);
        for entry in entries {
            out.push(self.render_activity_item(entry));
        }
    }

    fn render_message_item(&self, msg: &TranscriptMessage) -> RenderedItem {
        let clean = terminal_text(&msg.text);
        let code_blocks = extract_code_blocks(&clean);
        match msg.role.as_str() {
            "user" => {
                let mut lines = vec![Line::raw("")];
                for (idx, row) in clean.split('\n').enumerate() {
                    let prefix = if idx == 0 {
                        Span::styled("› ", self.theme.accent_bold())
                    } else {
                        Span::raw("  ")
                    };
                    lines.push(Line::from(vec![
                        prefix,
                        Span::styled(row.to_owned(), self.theme.bold()),
                    ]));
                }
                RenderedItem {
                    activity_id: None,
                    copy_text: msg.text.clone(),
                    code_blocks,
                    is_assistant: false,
                    lines,
                }
            }
            "assistant" => {
                let mut lines = vec![Line::raw("")];
                lines.extend(markdown::render_markdown(
                    &clean,
                    self.theme,
                    Span::styled("• ", self.theme.bold()),
                    "  ",
                ));
                if msg.streaming {
                    lines.push(Line::styled("  …streaming", self.theme.dim()));
                }
                RenderedItem {
                    activity_id: None,
                    copy_text: msg.text.clone(),
                    code_blocks,
                    is_assistant: true,
                    lines,
                }
            }
            _ => RenderedItem {
                activity_id: None,
                copy_text: msg.text.clone(),
                code_blocks,
                is_assistant: false,
                lines: vec![Line::styled(
                    format!("  {}", one_line(&clean)),
                    self.theme.dim(),
                )],
            },
        }
    }

    fn render_activity_item(&self, entry: &ActivityEntry) -> RenderedItem {
        let expanded = self.expanded_activity.contains(&entry.id);
        let chevron = if expanded { "▾" } else { "▸" };
        let (header, detail_lines, copy_text) = match &entry.kind {
            ActivityEntryKind::Command {
                command,
                exit_code,
                output_preview,
            } => {
                let mut spans = vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled("Ran ", self.theme.bold()),
                    Span::styled(truncate_to_width(&one_line(command), 72), self.theme.dim()),
                ];
                if let Some(code) = exit_code
                    && *code != 0
                {
                    spans.push(Span::styled(format!(" (exit {code})"), self.theme.error()));
                }
                let mut details = Vec::new();
                if let Some(out) = output_preview {
                    for row in terminal_text(out).split('\n').take(12) {
                        details.push(Line::from(vec![
                            Span::styled("    │ ", self.theme.border()),
                            Span::styled(row.to_owned(), self.theme.dim()),
                        ]));
                    }
                }
                let copy = match output_preview {
                    Some(out) => format!("{command}\n{out}"),
                    None => command.clone(),
                };
                (Line::from(spans), details, copy)
            }
            ActivityEntryKind::FileChange { verb, paths } => {
                let first = paths
                    .first()
                    .map(|p| one_line(&relative_path(p, &self.project_root)))
                    .unwrap_or_default();
                let summary = if paths.len() > 1 {
                    format!("{first} (+{} more)", paths.len() - 1)
                } else {
                    first
                };
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled(format!("{} ", one_line(verb)), self.theme.bold()),
                    Span::styled(summary, self.theme.accent()),
                ]);
                let details: Vec<Line<'static>> = paths
                    .iter()
                    .map(|p| {
                        Line::from(vec![
                            Span::styled("    • ", self.theme.border()),
                            Span::styled(
                                one_line(&relative_path(p, &self.project_root)),
                                self.theme.dim(),
                            ),
                        ])
                    })
                    .collect();
                (header, details, paths.join("\n"))
            }
            ActivityEntryKind::Reasoning { text } => {
                let line_count = text.lines().count().max(1);
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled(
                        format!("Reasoning ({line_count} lines)"),
                        self.theme.italic_dim(),
                    ),
                ]);
                let details: Vec<Line<'static>> = terminal_text(text)
                    .split('\n')
                    .map(|row| {
                        Line::from(vec![
                            Span::styled("    │ ", self.theme.border()),
                            Span::styled(row.to_owned(), self.theme.italic_dim()),
                        ])
                    })
                    .collect();
                (header, details, text.clone())
            }
            ActivityEntryKind::WebSearch { query } => {
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled("Searched ", self.theme.bold()),
                    Span::styled(truncate_to_width(&one_line(query), 72), self.theme.dim()),
                ]);
                (header, Vec::new(), query.clone())
            }
            ActivityEntryKind::Tool { name, summary } => {
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled("Tool ", self.theme.bold()),
                    Span::styled(one_line(name), self.theme.dim()),
                ]);
                let details = summary
                    .as_ref()
                    .map(|s| {
                        terminal_text(s)
                            .split('\n')
                            .map(|r| {
                                Line::from(vec![
                                    Span::styled("    │ ", self.theme.border()),
                                    Span::styled(r.to_owned(), self.theme.dim()),
                                ])
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let copy = summary.clone().unwrap_or_else(|| name.clone());
                (header, details, copy)
            }
            ActivityEntryKind::Subagent {
                title,
                progress,
                child_thread_id,
            } => {
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled("Subagent ", self.theme.bold()),
                    Span::styled(one_line(title), self.theme.accent()),
                ]);
                let mut details = Vec::new();
                if let Some(prog) = progress {
                    details.push(Line::from(vec![
                        Span::styled("    │ ", self.theme.border()),
                        Span::styled(one_line(prog), self.theme.dim()),
                    ]));
                }
                if let Some(cid) = child_thread_id {
                    details.push(Line::from(vec![
                        Span::styled("    │ thread: ", self.theme.border()),
                        Span::styled(one_line(cid), self.theme.dim()),
                    ]));
                }
                (header, details, title.clone())
            }
            ActivityEntryKind::Error { message } => {
                let header = Line::from(vec![
                    Span::styled("  ■ ", self.theme.error()),
                    Span::styled(one_line(message), self.theme.error()),
                ]);
                let details = vec![Line::from(vec![
                    Span::styled("    │ ", self.theme.error()),
                    Span::styled(terminal_text(message), self.theme.error()),
                ])];
                (header, details, message.clone())
            }
        };

        let mut lines = vec![header];
        if expanded {
            lines.extend(detail_lines);
        }
        RenderedItem {
            activity_id: Some(entry.id.clone()),
            copy_text,
            code_blocks: Vec::new(),
            is_assistant: false,
            lines,
        }
    }
}

fn extract_code_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut current = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_block {
                blocks.push(current.join("\n"));
                current.clear();
                in_block = false;
            } else {
                in_block = true;
            }
        } else if in_block {
            current.push(line);
        }
    }
    blocks
}

fn continuation_for_line(line: &Line<'_>, theme: Theme) -> Vec<Span<'static>> {
    let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    if plain.starts_with("    │ ") {
        vec![Span::styled("    │ ", theme.border())]
    } else if plain.starts_with("  │ ") {
        vec![Span::styled("  │ ", theme.border())]
    } else if plain.starts_with("│ ") {
        vec![Span::styled("│ ", theme.border())]
    } else if plain.starts_with("› ") || plain.starts_with("• ") || plain.starts_with("  ") {
        vec![Span::raw("  ")]
    } else {
        Vec::new()
    }
}
