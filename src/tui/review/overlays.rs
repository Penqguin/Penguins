//! Inline overlays inside the Thread review view: Baseline selector, Comment editor, and Help.

use super::diff_view::format_anchor_tag;
use crate::one_line;
use crate::protocol::BranchInfo;
use crate::review::{
    ActiveComparison, CommentAnchor, FileVersionDigest, ReviewComment, ReviewScope,
    SkippedBaseline, TurnAttributionState, TurnAttributionSummary,
};
use crate::theme::{Theme, truncate_to_width};
use crate::tui::modals::centered_rect;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui_textarea::{CursorMove, TextArea};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaselineChoice {
    Auto,
    Uncommitted,
    SinceReview,
    Branch(Option<String>),
}

#[derive(Clone, Debug)]
pub struct BaselineOption {
    pub label: String,
    pub detail: String,
    pub choice: BaselineChoice,
}

pub struct BaselineSelectorState {
    pub options: Vec<BaselineOption>,
    pub selected: usize,
    pub custom_branch_active: bool,
    pub custom_input: String,
    pub comparison: ActiveComparison,
    pub available_turns: Vec<TurnAttributionSummary>,
}

impl BaselineSelectorState {
    pub fn new(
        comparison: ActiveComparison,
        branches: Vec<BranchInfo>,
        remembered_base: Option<&str>,
        available_turns: Vec<TurnAttributionSummary>,
    ) -> Self {
        let mut options = vec![
            BaselineOption {
                label: "Auto (recommended)".into(),
                detail:
                    "Previous Reviewed -> configured/remembered base -> divergence -> uncommitted"
                        .into(),
                choice: BaselineChoice::Auto,
            },
            BaselineOption {
                label: "Since last Reviewed snapshot".into(),
                detail: "Compare against the last full Reviewed snapshot".into(),
                choice: BaselineChoice::SinceReview,
            },
            BaselineOption {
                label: "Uncommitted changes only".into(),
                detail: "Working tree + staged + untracked vs HEAD (narrow scope)".into(),
                choice: BaselineChoice::Uncommitted,
            },
        ];

        if let Some(base) = remembered_base.filter(|s| !s.trim().is_empty()) {
            options.push(BaselineOption {
                label: format!("Branch: {} (remembered)", one_line(base)),
                detail: "Compare against remembered per-worktree base".into(),
                choice: BaselineChoice::Branch(Some(base.to_owned())),
            });
        }
        for branch in branches {
            if remembered_base.is_some_and(|r| r == branch.name) {
                continue;
            }
            let suffix = if branch.is_default {
                " [default]"
            } else if branch.is_remote {
                " [remote]"
            } else {
                ""
            };
            options.push(BaselineOption {
                label: format!("Branch: {}{suffix}", one_line(&branch.name)),
                detail: "Compare against selected base branch (remembered per worktree)".into(),
                choice: BaselineChoice::Branch(Some(branch.name)),
            });
        }
        options.push(BaselineOption {
            label: "Enter custom branch or commit ref...".into(),
            detail: "Type any Git branch, tag, or commit OID".into(),
            choice: BaselineChoice::Branch(None),
        });

        Self {
            options,
            selected: 0,
            custom_branch_active: false,
            custom_input: remembered_base.unwrap_or("").to_owned(),
            comparison,
            available_turns,
        }
    }

    pub fn scope_for_choice(choice: &BaselineChoice, custom_ref: &str) -> Option<ReviewScope> {
        match choice {
            BaselineChoice::Auto => Some(ReviewScope::Auto),
            BaselineChoice::Uncommitted => Some(ReviewScope::Uncommitted),
            BaselineChoice::SinceReview => Some(ReviewScope::SinceReview),
            BaselineChoice::Branch(Some(r)) => Some(ReviewScope::Branch {
                base_ref: Some(r.clone()),
            }),
            BaselineChoice::Branch(None) => {
                let trimmed = custom_ref.trim();
                (!trimmed.is_empty()).then(|| ReviewScope::Branch {
                    base_ref: Some(trimmed.to_owned()),
                })
            }
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let popup = centered_rect(area, 82, 24);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(
                " Baseline & Scope Selector ",
                theme.accent_bold(),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 6 || inner.width < 20 {
            return;
        }
        let w = inner.width as usize;

        let info_h =
            if self.comparison.skipped_baselines.is_empty() && self.available_turns.is_empty() {
                2u16
            } else {
                5u16.min(inner.height / 3)
            };
        let input_h = u16::from(self.custom_branch_active);
        let [header_area, list_area, input_area, info_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(input_h),
            Constraint::Length(info_h),
            Constraint::Length(1),
        ])
        .areas(inner);

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                &format!("Active: {}", one_line(&self.comparison.baseline_label)),
                w,
            ))
            .style(theme.bold()),
            header_area,
        );

        let visible = list_area.height as usize;
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let rows: Vec<Line<'static>> = self
            .options
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(idx, opt)| {
                let active = idx == self.selected;
                let marker = if active { "› " } else { "  " };
                let line = format!("{marker}{} — {}", opt.label, opt.detail);
                let style = if active {
                    theme.selected()
                } else {
                    Style::default()
                };
                Line::styled(truncate_to_width(&line, w), style)
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), list_area);

        if self.custom_branch_active {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("Ref: ", theme.accent_bold()),
                    Span::raw(one_line(&self.custom_input)),
                ])),
                input_area,
            );
        }

        let mut info_lines = Vec::new();
        for SkippedBaseline { label, reason, .. } in
            self.comparison.skipped_baselines.iter().take(2)
        {
            info_lines.push(Line::styled(
                truncate_to_width(
                    &format!("Skipped {}: {}", one_line(label), one_line(reason)),
                    w,
                ),
                theme.dim(),
            ));
        }
        if let Some(turn) = self.available_turns.first() {
            let reason = match &turn.state {
                TurnAttributionState::Unavailable { reason } => one_line(reason),
                TurnAttributionState::Reliable { paths, .. } => {
                    format!("{} reliably attributed file(s)", paths.len())
                }
            };
            info_lines.push(Line::styled(
                truncate_to_width(&format!("Turn scope: {reason}"), w),
                theme.dim(),
            ));
        }
        frame.render_widget(Paragraph::new(info_lines), info_area);

        let hint = if self.custom_branch_active {
            "Enter apply ref · Esc back"
        } else {
            "↑↓/j/k select · Enter apply · Esc close"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, w)).style(theme.dim()),
            hint_area,
        );
    }
}

pub enum CommentEditorOutcome {
    Continue,
    Cancel,
    Save(ReviewCommentDraft),
    SaveAndSend(ReviewCommentDraft),
    Reattach {
        id: String,
        original_comment: Option<ReviewComment>,
    },
    Delete {
        id: String,
        original_comment: Option<ReviewComment>,
    },
}

pub struct ReviewCommentDraft {
    pub existing_id: Option<String>,
    pub original_comment: Option<ReviewComment>,
    pub path: String,
    pub anchor: CommentAnchor,
    pub target_digest: Option<FileVersionDigest>,
    pub excerpt: String,
    pub body: String,
}

pub struct ReviewCommentEditor {
    pub existing_id: Option<String>,
    pub original_comment: Option<ReviewComment>,
    pub path: String,
    pub anchor: CommentAnchor,
    pub target_digest: Option<FileVersionDigest>,
    pub excerpt: String,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub input: TextArea<'static>,
    pub error: Option<String>,
}

impl ReviewCommentEditor {
    pub fn new(
        existing_id: Option<String>,
        path: String,
        anchor: CommentAnchor,
        target_digest: Option<FileVersionDigest>,
        excerpt: String,
        initial_body: &str,
    ) -> Self {
        let mut input = TextArea::default();
        input.set_cursor_line_style(Style::default());
        input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        if !initial_body.is_empty() {
            input.insert_str(initial_body);
            input.move_cursor(CursorMove::End);
        }
        Self {
            existing_id,
            original_comment: None,
            path,
            anchor,
            target_digest,
            excerpt,
            stale: false,
            stale_reason: None,
            input,
            error: None,
        }
    }

    pub fn with_stale(mut self, stale: bool, reason: Option<String>) -> Self {
        self.stale = stale;
        self.stale_reason = reason;
        self
    }

    pub fn with_original_comment(mut self, original: Option<ReviewComment>) -> Self {
        self.original_comment = original;
        self
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> CommentEditorOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => CommentEditorOutcome::Cancel,
            KeyCode::Char('c') if ctrl => CommentEditorOutcome::Cancel,
            KeyCode::Char('d') if ctrl => {
                if let Some(id) = &self.existing_id {
                    CommentEditorOutcome::Delete {
                        id: id.clone(),
                        original_comment: self.original_comment.clone(),
                    }
                } else {
                    CommentEditorOutcome::Cancel
                }
            }
            KeyCode::Enter if shift || alt => {
                self.input.insert_newline();
                self.error = None;
                CommentEditorOutcome::Continue
            }
            KeyCode::Char('j') if ctrl => {
                self.input.insert_newline();
                self.error = None;
                CommentEditorOutcome::Continue
            }
            KeyCode::Char('s') if alt => {
                let body = self.input.lines().join("\n").trim().to_owned();
                if body.is_empty() {
                    self.error = Some("Comment cannot be empty (Esc to cancel).".into());
                    CommentEditorOutcome::Continue
                } else {
                    CommentEditorOutcome::SaveAndSend(ReviewCommentDraft {
                        existing_id: self.existing_id.clone(),
                        original_comment: self.original_comment.clone(),
                        path: self.path.clone(),
                        anchor: self.anchor.clone(),
                        target_digest: self.target_digest.clone(),
                        excerpt: self.excerpt.clone(),
                        body,
                    })
                }
            }
            KeyCode::Char('a') if alt && self.stale => {
                if let Some(id) = &self.existing_id {
                    CommentEditorOutcome::Reattach {
                        id: id.clone(),
                        original_comment: self.original_comment.clone(),
                    }
                } else {
                    CommentEditorOutcome::Continue
                }
            }
            KeyCode::Enter | KeyCode::Char('s') if key.code == KeyCode::Enter || ctrl => {
                let body = self.input.lines().join("\n").trim().to_owned();
                if body.is_empty() {
                    self.error = Some("Comment cannot be empty (Esc to cancel).".into());
                    CommentEditorOutcome::Continue
                } else {
                    CommentEditorOutcome::Save(ReviewCommentDraft {
                        existing_id: self.existing_id.clone(),
                        original_comment: self.original_comment.clone(),
                        path: self.path.clone(),
                        anchor: self.anchor.clone(),
                        target_digest: self.target_digest.clone(),
                        excerpt: self.excerpt.clone(),
                        body,
                    })
                }
            }
            _ => {
                self.input.input(key);
                self.error = None;
                CommentEditorOutcome::Continue
            }
        }
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let popup = centered_rect(area, 74, 16);
        frame.render_widget(Clear, popup);
        let tag = format_anchor_tag(&self.anchor);
        let stale_suffix = if self.stale { " [STALE]" } else { "" };
        let title = if self.existing_id.is_some() {
            format!(" Edit Comment ({tag}{stale_suffix}) ")
        } else {
            format!(" Add Comment ({tag}) ")
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(if self.stale {
                theme.warning()
            } else {
                theme.accent()
            })
            .title(Span::styled(
                title,
                if self.stale {
                    theme.warning_bold()
                } else {
                    theme.accent_bold()
                },
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 5 || inner.width < 16 {
            return;
        }
        let w = inner.width as usize;
        let stale_h = u16::from(self.stale);
        let excerpt_h = if self.excerpt.trim().is_empty() { 0 } else { 2 };
        let [target_area, stale_area, excerpt_area, input_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(stale_h),
            Constraint::Length(excerpt_h),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(inner);

        frame.render_widget(
            Paragraph::new(truncate_to_width(
                &format!("{} ({tag})", one_line(&self.path)),
                w,
            ))
            .style(theme.bold()),
            target_area,
        );
        if stale_h > 0 {
            let reason = self
                .stale_reason
                .as_deref()
                .map(one_line)
                .unwrap_or_else(|| "Target changed since comment was written.".into());
            frame.render_widget(
                Paragraph::new(truncate_to_width(&format!("Stale: {reason}"), w))
                    .style(theme.warning()),
                stale_area,
            );
        }
        if excerpt_h > 0 {
            let preview_lines: Vec<Line<'static>> = self
                .excerpt
                .lines()
                .take(2)
                .map(|l| Line::styled(truncate_to_width(l, w), theme.dim()))
                .collect();
            frame.render_widget(Paragraph::new(preview_lines), excerpt_area);
        }
        frame.render_widget(&self.input, input_area);

        let hint = self
            .error
            .as_deref()
            .unwrap_or(if self.existing_id.is_some() && self.stale {
                "Enter/Ctrl+S save · Alt+S send now · Alt+A reattach · Ctrl+D discard · Esc cancel"
            } else if self.existing_id.is_some() {
                "Enter/Ctrl+S save · Alt+S send now · Shift+Enter newline · Ctrl+D delete · Esc cancel"
            } else {
                "Enter/Ctrl+S save to batch · Alt+S send now · Shift+Enter newline · Esc cancel"
            });
        let style = if self.error.is_some() {
            theme.error()
        } else {
            theme.dim()
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, w)).style(style),
            hint_area,
        );
    }
}

pub fn render_review_help(area: Rect, frame: &mut Frame<'_>, theme: Theme) {
    let popup = centered_rect(area, 76, 20);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(theme.accent())
        .title(Span::styled(
            " Thread Review Shortcuts ",
            theme.accent_bold(),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let lines = vec![
        Line::styled("Navigation", theme.bold()),
        Line::raw("  j / k, ↑ / ↓, gg / G   Move by line or jump to start / end"),
        Line::raw("  Ctrl+d / Ctrl+u        Scroll half a page down / up"),
        Line::raw("  n / p                  Next / previous hunk"),
        Line::raw("  ] / [                  Next / previous file"),
        Line::raw("  Tab                    Switch navigator and diff focus"),
        Line::raw("  \\ or Ctrl+B            Collapse / expand file navigator"),
        Line::raw("  Enter or z             Expand / collapse current file"),
        Line::raw(""),
        Line::styled("Review & State", theme.bold()),
        Line::raw("  Space                  Toggle current file viewed"),
        Line::raw("  m                      Mark viewed and advance to next unviewed file"),
        Line::raw(
            "  v / c                  Select line range / add or edit comment (Alt+S send now)",
        ),
        Line::raw("  a / D                  Reattach stale comment / discard selected comment"),
        Line::raw(
            "  s / R / M              Preview Send feedback / Request changes / Mark reviewed",
        ),
        Line::raw("  Ctrl+R / Alt+D         Reconcile pending delivery / dismiss (checks first)"),
        Line::raw("  b                      Baseline & scope selector"),
        Line::raw("  P                      Pin / unpin originating Thread"),
        Line::raw("  f / r                  Toggle fullscreen (tmux) / refresh snapshot"),
        Line::raw(
            "  X                      Clean up bounded history (preserves unfinished & comments)",
        ),
        Line::raw("  /  (> / < next/prev)   Search diff paths and lines"),
        Line::raw("  ? / Esc / q            Help / return to previous context / close pane"),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
