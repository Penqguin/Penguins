//! Polished unified diff renderer, collapsible file navigator, and status banners (Phase 2).

use super::diff_view::{
    DiffDisplayRow, DiffRowKind, change_badge, collapse_reason_label, file_display_name,
};
use super::overlays::render_review_help;
use super::{ReviewFocus, ReviewRenderMode, ReviewWorkspace, ThreadReviewSession};
use crate::one_line;
use crate::review::{DiffLineKind, ReviewScope};
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

const NARROW_NAV_COLS: u16 = 78;

impl ReviewWorkspace {
    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.last_area = area;
        self.nav_area = Rect::default();
        self.diff_area = Rect::default();

        let Some(origin) = self.origin.clone() else {
            let msg = self
                .toast()
                .map(str::to_owned)
                .unwrap_or_else(|| "No Thread selected for review.".to_owned());
            let style = if self.toast().is_some() {
                self.theme.error()
            } else {
                self.theme.dim()
            };
            frame.render_widget(
                Paragraph::new(msg).style(style).wrap(Wrap { trim: false }),
                area,
            );
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());

        if let Some(err) = self.errors.get(&key).cloned() {
            self.render_error_panel(frame, area, &origin.env_id, &origin.thread_id, &err);
            if self.help_open {
                render_review_help(area, frame, self.theme);
            } else if let Some(ref preview) = self.review_preview {
                preview.render(area, frame, self.theme);
            }
            return;
        }
        if !self.sessions.contains_key(&key) {
            let msg = self
                .toast()
                .map(str::to_owned)
                .unwrap_or_else(|| "Loading review snapshot...".to_owned());
            let style = if self.toast().is_some() {
                self.theme.accent_bold()
            } else {
                self.theme.dim()
            };
            frame.render_widget(Paragraph::new(msg).style(style), area);
            if let Some(ref preview) = self.review_preview {
                preview.render(area, frame, self.theme);
            }
            return;
        }

        let (
            header_lines,
            warning_lines,
            can_split_nav,
            nav_visible,
            nav_width,
            footer_search,
            toast_msg,
        ) = {
            let sess = &self.sessions[&key];
            let header_lines = self.build_header_lines(sess, area.width as usize);
            let warning_lines = self.build_warning_lines(sess, area.width as usize);
            let can_split_nav = area.width >= NARROW_NAV_COLS;
            let nav_visible = self.layout_prefs.navigator_open && can_split_nav;
            let nav_width = self
                .layout_prefs
                .navigator_width
                .clamp(22, (area.width / 2).max(22));
            let footer_search = if self.search_active || !sess.search_query.is_empty() {
                Some((
                    self.search_active,
                    sess.search_query.clone(),
                    sess.search_matches.len(),
                    if sess.search_matches.is_empty() {
                        0
                    } else {
                        sess.search_match_idx + 1
                    },
                ))
            } else {
                None
            };
            let toast_msg = self.toast().map(str::to_owned);
            (
                header_lines,
                warning_lines,
                can_split_nav,
                nav_visible,
                nav_width,
                footer_search,
                toast_msg,
            )
        };

        let header_h = header_lines.len() as u16;
        let warning_h = (warning_lines.len() as u16).min((area.height / 2).max(3));
        let search_h = u16::from(footer_search.is_some());
        let toast_h = u16::from(toast_msg.is_some());
        let hint_h = 1u16;

        let [
            header_area,
            warning_area,
            body_area,
            search_area,
            toast_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(header_h),
            Constraint::Length(warning_h),
            Constraint::Min(3),
            Constraint::Length(search_h),
            Constraint::Length(toast_h),
            Constraint::Length(hint_h),
        ])
        .areas(area);

        frame.render_widget(Paragraph::new(header_lines), header_area);
        if warning_h > 0 {
            frame.render_widget(
                Paragraph::new(warning_lines).wrap(Wrap { trim: false }),
                warning_area,
            );
        }

        let nav_drawer_narrow = {
            let sess = &self.sessions[&key];
            !can_split_nav && sess.focus == ReviewFocus::Navigator
        };

        if nav_visible {
            let [nav_area, diff_area] =
                Layout::horizontal([Constraint::Length(nav_width), Constraint::Min(24)])
                    .areas(body_area);
            self.nav_area = nav_area;
            self.diff_area = diff_area;
            self.render_navigator(frame, nav_area, &key);
            self.render_diff(frame, diff_area, &key);
        } else {
            self.diff_area = body_area;
            self.render_diff(frame, body_area, &key);
            if nav_drawer_narrow && body_area.width >= 20 && body_area.height >= 4 {
                let drawer_w = nav_width.min(body_area.width.saturating_sub(4).max(16));
                let drawer = Rect::new(body_area.x, body_area.y, drawer_w, body_area.height);
                self.nav_area = drawer;
                frame.render_widget(Clear, drawer);
                self.render_navigator(frame, drawer, &key);
            }
        }

        if let Some((active, query, total, current)) = footer_search {
            let prefix = if active { "/" } else { "Search: " };
            let count_str = if query.trim().is_empty() {
                String::new()
            } else if total == 0 {
                " (0 matches)".to_owned()
            } else {
                format!(" ({current}/{total})")
            };
            let line = Line::from(vec![
                Span::styled(prefix, self.theme.accent_bold()),
                Span::raw(one_line(&query)),
                Span::styled(count_str, self.theme.dim()),
            ]);
            frame.render_widget(Paragraph::new(line), search_area);
        }

        if let Some(msg) = toast_msg {
            frame.render_widget(
                Paragraph::new(truncate_to_width(
                    &one_line(&msg),
                    toast_area.width as usize,
                ))
                .style(self.theme.accent_bold()),
                toast_area,
            );
        }

        let nav_hint = if self.layout_prefs.navigator_open {
            "\\ hide files"
        } else {
            "\\ show files"
        };
        let hint_text = if area.width < 92 {
            "j/k · Space/m view · v/c comment · s send · R req · M done · a reattach · ? help · Esc"
                .to_owned()
        } else {
            format!(
                "j/k · n/p hunk · ]/[ file · Tab focus · {nav_hint} · Space/m view · v/c comment · s send · R req-chg · M mark-rev · b base · P pin · ? help"
            )
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(&hint_text, hint_area.width as usize))
                .style(self.theme.dim()),
            hint_area,
        );

        if self.help_open {
            render_review_help(area, frame, self.theme);
        } else if let Some(ref preview) = self.review_preview {
            preview.render(area, frame, self.theme);
        } else if let Some(ref menu) = self.baseline_menu {
            menu.render(area, frame, self.theme);
        } else if let Some(ref editor) = self.comment_editor {
            editor.render(area, frame, self.theme);
        }
    }

    fn build_header_lines(&self, sess: &ThreadReviewSession, width: usize) -> Vec<Line<'static>> {
        let snap = &sess.snapshot;
        let mode_badge = match self.mode {
            ReviewRenderMode::StandaloneFullscreen => "[FULLSCREEN]",
            ReviewRenderMode::TmuxPane { zoomed: true } => "[FULLSCREEN]",
            ReviewRenderMode::TmuxPane { zoomed: false } => "[SPLIT]",
        };
        let pin_badge = if self.pinned {
            "[PINNED]"
        } else {
            "[FOLLOWING]"
        };
        let pin_style = if self.pinned {
            self.theme.warning_bold()
        } else {
            self.theme.accent()
        };
        let thread_title = one_line(&snap.checkout.thread_title);
        let thread_id_text = one_line(&snap.checkout.thread_id);
        let scope_label = match &sess.scope {
            ReviewScope::Auto => "Auto",
            ReviewScope::SinceReview => "Since-review",
            ReviewScope::Branch { .. } => "Branch",
            ReviewScope::Uncommitted => "Uncommitted",
            ReviewScope::Turn { .. } => "Turn",
        };
        let viewed = sess.viewed_count();
        let total = snap.files.len();
        let stale_comments = sess.comments.iter().filter(|c| c.stale).count();
        let comment_summary = if sess.comments.is_empty() {
            String::new()
        } else if stale_comments > 0 {
            format!(" · {}c ({stale_comments} stale)", sess.comments.len())
        } else {
            format!(" · {}c", sess.comments.len())
        };
        let stats = format!(
            "{viewed}/{total} viewed · +{} -{}{comment_summary}",
            snap.total_stats.added_lines, snap.total_stats.removed_lines
        );

        let row1 = build_header_row1(
            &thread_title,
            &thread_id_text,
            pin_badge,
            pin_style,
            mode_badge,
            &stats,
            width,
            self.theme,
        );

        let branch_part = snap
            .comparison
            .head_branch
            .as_deref()
            .map(|b| format!("HEAD:{b}"))
            .unwrap_or_else(|| "HEAD:detached".to_owned());
        let oid_part = snap
            .comparison
            .head_oid
            .as_deref()
            .map(|o| format!("@{}", &o[..o.len().min(7)]))
            .unwrap_or_default();
        let fallback_tag = if snap.comparison.is_automatic_fallback {
            " · auto fallback"
        } else if !snap.comparison.is_full_review_eligible {
            " · narrow scope"
        } else {
            ""
        };
        let row2 = format!(
            "Scope: {scope_label} · {}{fallback_tag} · {branch_part}{oid_part} · {}",
            one_line(&snap.comparison.baseline_label),
            one_line(&snap.checkout.checkout_path.to_string_lossy()),
        );

        vec![
            row1,
            Line::styled(truncate_to_width(&row2, width), self.theme.dim()),
        ]
    }

    fn build_warning_lines(&self, sess: &ThreadReviewSession, width: usize) -> Vec<Line<'static>> {
        let snap = &sess.snapshot;
        let mut raw_lines = Vec::new();

        if let Some(ref pending) = sess.pending_delivery {
            let short_id = super::format::short_snapshot_id(&pending.client_message_id);
            let snap_short = super::format::short_snapshot_id(&pending.snapshot_id);
            let label = super::format::action_label(pending.action);
            raw_lines.push(Line::styled(
                format!(
                    "! DELIVERY PENDING ({label}, msg:{short_id}, snap:{snap_short}) — no auto-resend; Ctrl+R reconciles · Alt+D dismisses"
                ),
                self.theme.warning_bold(),
            ));
        }

        if let Some(ref reattach) = self.reattach_target
            && reattach.env_id == snap.checkout.env_id
            && reattach.thread_id == snap.checkout.thread_id
        {
            raw_lines.push(Line::styled(
                "! REATTACH STALE COMMENT — select target line/range (v) or file, press Enter/c to reattach · Esc cancels",
                self.theme.accent_bold(),
            ));
        }

        if let Some(ref notice) = sess.newer_changes {
            raw_lines.push(Line::styled(
                format!(
                    "! NEWER EDITS DETECTED ({}) — snapshot frozen while reading; press r to refresh",
                    one_line(&notice.summary)
                ),
                self.theme.warning_bold(),
            ));
        }

        let stale_count = sess.comments.iter().filter(|c| c.stale).count();
        if stale_count > 0 {
            raw_lines.push(Line::styled(
                format!(
                    "! {stale_count} STALE COMMENT(S) — original excerpts preserved; inspect [STALE] entries or edit with c"
                ),
                self.theme.warning_bold(),
            ));
        }

        if let Some(ref warn) = sess.persistence_warning {
            raw_lines.push(Line::styled(
                format!("! Review persistence warning: {}", one_line(warn)),
                self.theme.warning(),
            ));
        }

        if let Some(turn_id) = &sess.fallback_turn_id {
            raw_lines.push(Line::styled(
                format!(
                    "! Turn `{turn_id}` fallback: exact per-Turn attribution is unavailable; showing Thread scope."
                ),
                self.theme.warning(),
            ));
        }

        if let Some(shared) = &snap.checkout.shared_worktree {
            let participants: Vec<String> = shared
                .participating_threads
                .iter()
                .map(|p| format!("{} ({})", one_line(&p.title), one_line(&p.thread_id)))
                .collect();
            raw_lines.push(Line::styled(
                format!(
                    "! SHARED WORKTREE `{}`",
                    one_line(&shared.checkout_path.to_string_lossy()),
                ),
                self.theme.warning_bold(),
            ));
            raw_lines.push(Line::styled(
                format!("  Participants: {}", participants.join(", ")),
                self.theme.warning_bold(),
            ));
            if let Some(limit) = shared.attribution_limits.first() {
                raw_lines.push(Line::styled(
                    format!("  {}", one_line(limit)),
                    self.theme.warning(),
                ));
            }
        }

        if snap.integrity.is_incomplete() || snap.files_truncated {
            let mut reasons: Vec<String> = snap
                .integrity
                .reasons()
                .iter()
                .map(|r| one_line(r))
                .collect();
            if snap.files_truncated && reasons.is_empty() {
                reasons.push("File list truncated at snapshot limits.".into());
            }
            raw_lines.push(Line::styled(
                format!("! INCOMPLETE SNAPSHOT: {}", reasons.join("; ")),
                self.theme.error(),
            ));
        }

        let wrap_w = width.max(8);
        let mut wrapped = Vec::new();
        for line in raw_lines {
            wrapped.extend(crate::theme::wrap_styled_line(&line, wrap_w, &[]));
        }
        wrapped
    }

    fn render_navigator(&mut self, frame: &mut Frame<'_>, area: Rect, key: &(String, String)) {
        let sess = self.sessions.get_mut(key).expect("session checked");
        let focused = sess.focus == ReviewFocus::Navigator;
        let block = Block::default()
            .borders(Borders::RIGHT)
            .border_style(if focused {
                self.theme.accent()
            } else {
                self.theme.border()
            })
            .title(Span::styled(
                format!(" Files ({}) ", sess.snapshot.files.len()),
                if focused {
                    self.theme.accent_bold()
                } else {
                    self.theme.bold()
                },
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width < 4 {
            return;
        }
        self.nav_viewport_height = inner.height as usize;

        let view_h = inner.height as usize;
        if sess.selected_file_idx < sess.nav_scroll {
            sess.nav_scroll = sess.selected_file_idx;
        } else if sess.selected_file_idx >= sess.nav_scroll + view_h {
            sess.nav_scroll = sess.selected_file_idx + 1 - view_h;
        }

        let w = inner.width as usize;
        let lines: Vec<Line<'static>> = if sess.snapshot.files.is_empty() {
            vec![Line::styled(
                truncate_to_width("  No changed files", w),
                self.theme.dim(),
            )]
        } else {
            sess.snapshot
                .files
                .iter()
                .enumerate()
                .skip(sess.nav_scroll)
                .take(view_h)
                .map(|(idx, file)| {
                    let selected = idx == sess.selected_file_idx;
                    let viewed = sess.is_file_viewed(&file.path);
                    let collapsed = sess.collapsed_files.contains(&file.path);
                    let c_count = sess.comment_count_for(&file.path);
                    let stale_count = sess.stale_comment_count_for(&file.path);

                    let check = if viewed { "✓" } else { " " };
                    let chevron = if collapsed { "▸" } else { "▾" };
                    let badge = change_badge(file.change_kind);
                    let stats = if file.stats.added_lines > 0 || file.stats.removed_lines > 0 {
                        format!(" +{}/-{}", file.stats.added_lines, file.stats.removed_lines)
                    } else if let Some(reason) = collapse_reason_label(file) {
                        format!(" [{reason}]")
                    } else {
                        String::new()
                    };
                    let comments_tag = if c_count > 0 && stale_count > 0 {
                        format!(" [{c_count}c,{stale_count}!]")
                    } else if c_count > 0 {
                        format!(" [{c_count}c]")
                    } else {
                        String::new()
                    };
                    let label = format!(
                        "[{check}] {chevron} {badge} {}{stats}{comments_tag}",
                        file_display_name(file)
                    );
                    let style = if selected {
                        self.theme.selected()
                    } else if viewed {
                        self.theme.dim()
                    } else {
                        Style::default()
                    };
                    Line::styled(truncate_to_width(&label, w), style)
                })
                .collect()
        };
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_diff(&mut self, frame: &mut Frame<'_>, area: Rect, key: &(String, String)) {
        let sess = self.sessions.get_mut(key).expect("session checked");
        let focused = sess.focus == ReviewFocus::Diff;
        let block = Block::default().borders(Borders::NONE).title(Span::styled(
            if focused {
                " Diff [focused] "
            } else {
                " Diff "
            },
            if focused {
                self.theme.accent_bold()
            } else {
                self.theme.dim()
            },
        ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width < 8 {
            return;
        }
        self.diff_viewport_height = inner.height as usize;

        if sess.snapshot.files.is_empty() && sess.rows.is_empty() {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::raw(""),
                    Line::styled(
                        "  No changes in the active comparison scope.",
                        self.theme.dim(),
                    ),
                    Line::styled(
                        "  Press `b` to change baseline/scope or `r` to refresh.",
                        self.theme.dim(),
                    ),
                ]),
                inner,
            );
            return;
        }

        let view_h = inner.height as usize;
        if sess.diff_cursor < sess.diff_scroll {
            sess.diff_scroll = sess.diff_cursor;
        } else if sess.diff_cursor >= sess.diff_scroll + view_h {
            sess.diff_scroll = sess.diff_cursor + 1 - view_h;
        }

        let w = inner.width as usize;
        let vis_range = sess
            .visual_anchor
            .map(|a| (a.min(sess.diff_cursor), a.max(sess.diff_cursor)));
        let search_needle = sess.search_query.trim().to_ascii_lowercase();

        let lines: Vec<Line<'static>> = sess
            .rows
            .iter()
            .enumerate()
            .skip(sess.diff_scroll)
            .take(view_h)
            .map(|(row_idx, row)| {
                let is_cursor = row_idx == sess.diff_cursor && focused;
                let in_visual = vis_range.is_some_and(|(lo, hi)| row_idx >= lo && row_idx <= hi);
                let is_search_hit = !search_needle.is_empty()
                    && !matches!(row.kind, DiffRowKind::Spacer)
                    && row.search_text.contains(&search_needle);
                render_diff_row(
                    row,
                    sess,
                    w,
                    is_cursor,
                    in_visual,
                    is_search_hit,
                    self.theme,
                )
            })
            .collect();

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_error_panel(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        env_id: &str,
        thread_id: &str,
        err: &str,
    ) {
        let pin_badge = if self.pinned {
            "[PINNED]"
        } else {
            "[FOLLOWING]"
        };
        let pin_style = if self.pinned {
            self.theme.warning_bold()
        } else {
            self.theme.accent()
        };
        let inner_w = area.width.saturating_sub(2) as usize;
        let title_prefix = " Thread Review Unavailable ";
        let title_line = if inner_w
            > crate::theme::display_width(title_prefix) + crate::theme::display_width(pin_badge)
        {
            Line::from(vec![
                Span::styled(title_prefix, self.theme.error()),
                Span::styled(format!("{pin_badge} "), pin_style),
            ])
        } else {
            Line::from(Span::styled(
                format!(
                    " {} ",
                    truncate_to_width(pin_badge, inner_w.saturating_sub(2))
                ),
                pin_style,
            ))
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.theme.error())
            .title(title_line);
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let lines = vec![
            Line::from(vec![
                Span::styled("Originating Thread: ", self.theme.dim()),
                Span::styled(
                    format!("{env_id} / {} ", one_line(thread_id)),
                    self.theme.bold(),
                ),
                Span::styled(pin_badge, pin_style),
            ]),
            Line::raw(""),
            Line::styled(one_line(err), self.theme.error()),
            Line::raw(""),
            Line::styled(
                "Local review only inspects local Environment checkouts (zero fallback).",
                self.theme.dim(),
            ),
            Line::styled(
                "Press r to refresh, P to pin/unpin, Esc or q to return.",
                self.theme.dim(),
            ),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

fn render_diff_row(
    row: &DiffDisplayRow,
    sess: &ThreadReviewSession,
    width: usize,
    is_cursor: bool,
    in_visual: bool,
    is_search_hit: bool,
    theme: Theme,
) -> Line<'static> {
    let cursor_prefix = if is_cursor { "▎" } else { " " };
    let mut base = match &row.kind {
        DiffRowKind::FileHeader => {
            let file = &sess.snapshot.files[row.file_idx];
            let viewed = if sess.is_file_viewed(&file.path) {
                "[✓]"
            } else {
                "[ ]"
            };
            let chevron = if sess.collapsed_files.contains(&file.path) {
                "▸"
            } else {
                "▾"
            };
            let badge = change_badge(file.change_kind);
            let mut tags = Vec::new();
            if let Some(reason) = collapse_reason_label(file) {
                tags.push(reason);
            }
            if file.untracked {
                tags.push("untracked");
            } else if file.staged && file.unstaged {
                tags.push("staged+unstaged");
            } else if file.staged {
                tags.push("staged");
            }
            let tag_str = if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            };
            let text = format!(
                "{cursor_prefix}━━ {viewed} {chevron} {badge} {} (+{}/-{}{} ━━",
                row.text,
                file.stats.added_lines,
                file.stats.removed_lines,
                if tag_str.is_empty() {
                    ")".to_owned()
                } else {
                    format!("){tag_str}")
                }
            );
            Line::styled(truncate_to_width(&text, width), theme.bold())
        }
        DiffRowKind::FileMeta => {
            let text = format!("{cursor_prefix}  {}", row.text);
            Line::styled(truncate_to_width(&text, width), theme.dim())
        }
        DiffRowKind::CollapsedHint => {
            let text = format!("{cursor_prefix}  {}", row.text);
            Line::styled(truncate_to_width(&text, width), theme.italic_dim())
        }
        DiffRowKind::HunkHeader => {
            let text = format!("{cursor_prefix}{}", row.text);
            Line::styled(truncate_to_width(&text, width), theme.accent_bold())
        }
        DiffRowKind::DiffLine {
            kind,
            old_line,
            new_line,
            no_trailing_newline,
        } => {
            let old_s = old_line
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".into());
            let new_s = new_line
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".into());
            let (sigil, style) = match kind {
                DiffLineKind::Context => (" ", Style::default()),
                DiffLineKind::Added => (
                    "+",
                    if theme.color {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default()
                    },
                ),
                DiffLineKind::Removed => (
                    "-",
                    if theme.color {
                        Style::default().fg(Color::Red)
                    } else {
                        Style::default()
                    },
                ),
            };
            let eof_note = if *no_trailing_newline {
                " [no-eol]"
            } else {
                ""
            };
            let body = format!(
                "{cursor_prefix}{old_s} {new_s} {sigil}{}{eof_note}",
                row.text
            );
            Line::styled(truncate_to_width(&body, width), style)
        }
        DiffRowKind::InlineComment { .. } => {
            let text = format!("{cursor_prefix}  comment: {}", row.text);
            Line::styled(truncate_to_width(&text, width), theme.warning_bold())
        }
        DiffRowKind::Spacer => Line::raw(""),
    };

    if in_visual || is_cursor {
        let reversed = base.style.add_modifier(Modifier::REVERSED);
        base = base.style(reversed);
    } else if is_search_hit {
        base = base.style(theme.warning_bold());
    }
    base
}

#[allow(clippy::too_many_arguments)]
fn build_header_row1(
    thread_title: &str,
    thread_id: &str,
    pin_badge: &str,
    pin_style: Style,
    mode_badge: &str,
    stats: &str,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    use crate::theme::display_width;

    let pin_w = display_width(pin_badge);
    if width <= pin_w {
        return Line::from(Span::styled(truncate_to_width(pin_badge, width), pin_style));
    }

    let id_tag = format!("({thread_id})");
    let full_thread = format!("{thread_title} {id_tag}");
    let prefix = "Review ";
    let prefix_w = display_width(prefix);
    let thread_w = display_width(&full_thread);
    let mode_w = display_width(mode_badge);
    let stats_w = display_width(stats);

    if prefix_w + thread_w + 1 + pin_w + 1 + mode_w + 1 + stats_w <= width {
        return Line::from(vec![
            Span::styled(prefix, theme.accent_bold()),
            Span::styled(format!("{thread_title} "), theme.bold()),
            Span::styled(format!("{id_tag} "), theme.dim()),
            Span::styled(format!("{pin_badge} "), pin_style),
            Span::styled(format!("{mode_badge} "), theme.dim()),
            Span::styled(stats.to_owned(), theme.dim()),
        ]);
    }

    if prefix_w + thread_w + 1 + pin_w + 1 + mode_w <= width {
        return Line::from(vec![
            Span::styled(prefix, theme.accent_bold()),
            Span::styled(format!("{thread_title} "), theme.bold()),
            Span::styled(format!("{id_tag} "), theme.dim()),
            Span::styled(format!("{pin_badge} "), pin_style),
            Span::styled(mode_badge.to_owned(), theme.dim()),
        ]);
    }

    if prefix_w + thread_w + 1 + pin_w <= width {
        return Line::from(vec![
            Span::styled(prefix, theme.accent_bold()),
            Span::styled(format!("{thread_title} "), theme.bold()),
            Span::styled(format!("{id_tag} "), theme.dim()),
            Span::styled(pin_badge.to_owned(), pin_style),
        ]);
    }

    // Narrow header: reserve `pin_badge` on the right and fit `Review <thread> ` into `left_budget`.
    let left_budget = width - pin_w;
    let mut spans = Vec::new();
    if left_budget >= prefix_w + 5 {
        spans.push(Span::styled(prefix, theme.accent_bold()));
        let thread_budget = left_budget - prefix_w - 1;
        let id_w = display_width(&id_tag);
        if thread_budget >= id_w + 4 {
            let title_budget = thread_budget - id_w - 1;
            spans.push(Span::styled(
                format!("{} ", truncate_to_width(thread_title, title_budget)),
                theme.bold(),
            ));
            spans.push(Span::styled(format!("{id_tag} "), theme.dim()));
        } else {
            spans.push(Span::styled(
                format!("{} ", truncate_to_width(&full_thread, thread_budget)),
                theme.bold(),
            ));
        }
    } else if left_budget >= 2 {
        spans.push(Span::styled(
            format!("{} ", truncate_to_width(&full_thread, left_budget - 1)),
            theme.bold(),
        ));
    }
    spans.push(Span::styled(pin_badge.to_owned(), pin_style));
    Line::from(spans)
}
