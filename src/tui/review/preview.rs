//! Editable outgoing review preview bound strictly to its originating Thread and frozen snapshot
//! (Phase 4). No second confirmation modal is shown after preview.

use super::diff_view::format_anchor_tag;
use super::format::{
    action_label, baseline_advancement_note, format_outgoing_message, short_snapshot_id,
};
use crate::one_line;
use crate::review::{
    ReviewActionKind, ReviewComment, ReviewMergeBase, ReviewSnapshot, WorktreeIdentity,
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
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewFocus {
    Message,
    Comments,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewOutcome {
    Continue,
    Close,
    Submit,
}

const SELECTION_DIVERGENCE_WARNING: &str = "Comment selection changed after manual text edit — Ctrl+R regen (replaces edits) · Alt+R keep edits (revert selection).";
const SELECTION_DIVERGENCE_ERROR: &str = "Cannot submit: comment selection changed after editing outgoing text. Edits preserved — press Ctrl+R to regenerate or Alt+R (or re-toggle) to keep edits.";

/// Cached outgoing message draft bound to `(env_id, project_id, thread_id, worktree, snapshot_id, action)`
/// and exact full comment versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CachedPreviewDraft {
    pub(super) env_id: String,
    pub(super) project_id: String,
    pub(super) thread_id: String,
    pub(super) worktree: WorktreeIdentity,
    pub(super) snapshot_id: String,
    pub(super) action: ReviewActionKind,
    pub(super) text: String,
    pub(super) included_ids: BTreeSet<String>,
    pub(super) original_context_ids: BTreeSet<String>,
    pub(super) synced_included_ids: BTreeSet<String>,
    pub(super) synced_original_context_ids: BTreeSet<String>,
    pub(super) comment_versions: Vec<ReviewComment>,
    pub(super) message_edited: bool,
}

impl CachedPreviewDraft {
    pub(super) fn matches_context(
        &self,
        snapshot: &ReviewSnapshot,
        action: ReviewActionKind,
        comments: &[ReviewComment],
    ) -> bool {
        if self.env_id != snapshot.checkout.env_id
            || self.project_id != snapshot.checkout.project_id
            || self.thread_id != snapshot.checkout.thread_id
            || self.worktree != snapshot.checkout.worktree
            || self.snapshot_id != snapshot.snapshot_id
            || self.action != action
            || self.comment_versions != comments
        {
            return false;
        }
        let valid_ids: BTreeSet<&str> = comments.iter().map(|c| c.id.as_str()).collect();
        self.included_ids
            .iter()
            .chain(self.synced_included_ids.iter())
            .all(|id| valid_ids.contains(id.as_str()))
            && self
                .original_context_ids
                .iter()
                .all(|id| self.included_ids.contains(id))
            && self
                .synced_original_context_ids
                .iter()
                .all(|id| self.synced_included_ids.contains(id))
    }

    fn invalidation_reason(
        &self,
        snapshot: &ReviewSnapshot,
        action: ReviewActionKind,
        comments: &[ReviewComment],
    ) -> &'static str {
        if self.env_id != snapshot.checkout.env_id
            || self.project_id != snapshot.checkout.project_id
            || self.thread_id != snapshot.checkout.thread_id
            || self.worktree != snapshot.checkout.worktree
        {
            "Thread/checkout changed"
        } else if self.snapshot_id != snapshot.snapshot_id {
            "snapshot changed"
        } else if self.action != action {
            "action changed"
        } else if self.comment_versions != comments {
            "comments changed"
        } else {
            "draft selection inconsistent"
        }
    }
}

/// Live preview overlay strictly bound to its originating Thread and frozen snapshot.
pub struct ReviewPreviewState {
    pub env_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub worktree: WorktreeIdentity,
    pub snapshot_id: String,
    pub snapshot: ReviewSnapshot,
    pub merge_base: ReviewMergeBase,
    pub action: ReviewActionKind,
    pub immediate_comment_id: Option<String>,
    pub unviewed_count: usize,
    pub total_files: usize,
    pub has_newer_changes: bool,
    pub comments: Vec<ReviewComment>,
    pub included_ids: BTreeSet<String>,
    pub original_context_ids: BTreeSet<String>,
    pub synced_included_ids: BTreeSet<String>,
    pub synced_original_context_ids: BTreeSet<String>,
    pub selected_comment_idx: usize,
    pub focus: PreviewFocus,
    pub editor: TextArea<'static>,
    pub message_edited: bool,
    pub error: Option<String>,
    pub focus_changed_notice: Option<String>,
    pub cache_invalidated_notice: Option<String>,
}

fn default_included_ids(comments: &[ReviewComment], action: ReviewActionKind) -> BTreeSet<String> {
    if action == ReviewActionKind::MarkReviewed {
        return BTreeSet::new();
    }
    comments
        .iter()
        .filter(|c| !c.stale)
        .map(|c| c.id.clone())
        .collect()
}

impl ReviewPreviewState {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        snapshot: ReviewSnapshot,
        merge_base: ReviewMergeBase,
        action: ReviewActionKind,
        comments: Vec<ReviewComment>,
        unviewed_count: usize,
        has_newer_changes: bool,
        immediate_comment_id: Option<String>,
        cached: Option<CachedPreviewDraft>,
    ) -> Self {
        let mut included_ids = BTreeSet::new();
        let mut original_context_ids = BTreeSet::new();
        let synced_included_ids;
        let synced_original_context_ids;
        let mut message_edited = false;
        let mut cache_invalidated_notice = None;
        let initial_text;

        if let Some(ref comment_id) = immediate_comment_id {
            if let Some(comment) = comments.iter().find(|c| &c.id == comment_id) {
                included_ids.insert(comment.id.clone());
                if comment.stale {
                    original_context_ids.insert(comment.id.clone());
                }
            }
            synced_included_ids = included_ids.clone();
            synced_original_context_ids = original_context_ids.clone();
            initial_text = format_outgoing_message(
                &snapshot,
                action,
                &comments,
                &included_ids,
                &original_context_ids,
            );
        } else if action != ReviewActionKind::MarkReviewed
            && let Some(draft) = cached
        {
            if draft.matches_context(&snapshot, action, &comments) {
                included_ids = draft.included_ids;
                original_context_ids = draft.original_context_ids;
                synced_included_ids = draft.synced_included_ids;
                synced_original_context_ids = draft.synced_original_context_ids;
                message_edited = draft.message_edited;
                initial_text = draft.text;
            } else {
                let reason = draft.invalidation_reason(&snapshot, action, &comments);
                cache_invalidated_notice = Some(if draft.message_edited {
                    format!(
                        "Previous edited preview draft invalidated ({reason}) — regenerated from current comments."
                    )
                } else {
                    format!(
                        "Cached preview draft invalidated ({reason}) — regenerated from current comments."
                    )
                });
                included_ids = default_included_ids(&comments, action);
                synced_included_ids = included_ids.clone();
                synced_original_context_ids = original_context_ids.clone();
                initial_text = format_outgoing_message(
                    &snapshot,
                    action,
                    &comments,
                    &included_ids,
                    &original_context_ids,
                );
            }
        } else {
            // Default batch: valid comments included, stale comments excluded until explicit opt-in.
            included_ids = default_included_ids(&comments, action);
            synced_included_ids = included_ids.clone();
            synced_original_context_ids = original_context_ids.clone();
            initial_text = if action == ReviewActionKind::MarkReviewed {
                String::new()
            } else {
                format_outgoing_message(
                    &snapshot,
                    action,
                    &comments,
                    &included_ids,
                    &original_context_ids,
                )
            };
        }

        let mut editor = build_editor(&initial_text);
        if action == ReviewActionKind::MarkReviewed {
            editor = TextArea::default();
        }
        let focus = if action == ReviewActionKind::MarkReviewed {
            PreviewFocus::Comments
        } else {
            PreviewFocus::Message
        };
        let total_files = snapshot.files.len();
        Self {
            env_id: snapshot.checkout.env_id.clone(),
            project_id: snapshot.checkout.project_id.clone(),
            thread_id: snapshot.checkout.thread_id.clone(),
            thread_title: snapshot.checkout.thread_title.clone(),
            worktree: snapshot.checkout.worktree.clone(),
            snapshot_id: snapshot.snapshot_id.clone(),
            snapshot,
            merge_base,
            action,
            immediate_comment_id,
            unviewed_count,
            total_files,
            has_newer_changes,
            comments,
            included_ids,
            original_context_ids,
            synced_included_ids,
            synced_original_context_ids,
            selected_comment_idx: 0,
            focus,
            editor,
            message_edited,
            error: None,
            focus_changed_notice: None,
            cache_invalidated_notice,
        }
    }

    pub fn message_text(&self) -> String {
        self.editor.lines().join("\n")
    }

    pub(super) fn to_cached_draft(&self) -> CachedPreviewDraft {
        CachedPreviewDraft {
            env_id: self.env_id.clone(),
            project_id: self.project_id.clone(),
            thread_id: self.thread_id.clone(),
            worktree: self.worktree.clone(),
            snapshot_id: self.snapshot_id.clone(),
            action: self.action,
            text: self.message_text(),
            included_ids: self.included_ids.clone(),
            original_context_ids: self.original_context_ids.clone(),
            synced_included_ids: self.synced_included_ids.clone(),
            synced_original_context_ids: self.synced_original_context_ids.clone(),
            comment_versions: self.comments.clone(),
            message_edited: self.message_edited,
        }
    }

    /// Returns `true` when comment selection (`included_ids` / `original_context_ids`) has
    /// diverged from the selection the outgoing message text was last generated/synced for.
    pub fn selection_diverged(&self) -> bool {
        self.action != ReviewActionKind::MarkReviewed
            && (self.included_ids != self.synced_included_ids
                || self.original_context_ids != self.synced_original_context_ids)
    }

    /// Returns `true` when `current_comments` differs from the exact comment versions captured
    /// when this preview was created or last regenerated.
    pub fn comments_changed(&self, current_comments: &[ReviewComment]) -> bool {
        self.comments != current_comments
    }

    /// Validates that this preview is safe to submit against `current_snapshot` and
    /// `current_comments`, rejecting selection/text divergence, snapshot/identity mismatch, or
    /// any comment version change since the preview was built.
    pub fn validate_for_submit(
        &self,
        current_snapshot: &ReviewSnapshot,
        current_comments: &[ReviewComment],
    ) -> Result<(), String> {
        if self.env_id != current_snapshot.checkout.env_id
            || self.project_id != current_snapshot.checkout.project_id
            || self.thread_id != current_snapshot.checkout.thread_id
            || self.worktree != current_snapshot.checkout.worktree
            || self.snapshot_id != current_snapshot.snapshot_id
        {
            return Err(
                "Review snapshot changed since preview opened; close and reopen preview."
                    .to_owned(),
            );
        }
        if self.selection_diverged() {
            return Err(SELECTION_DIVERGENCE_ERROR.to_owned());
        }
        if self.action != ReviewActionKind::MarkReviewed && self.comments != current_comments {
            return Err(
                "Comments changed since preview opened; close and reopen preview before sending."
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Reverts comment selection back to the last synced selection, preserving edited text.
    pub fn revert_selection_to_synced(&mut self) {
        if self.action == ReviewActionKind::MarkReviewed || !self.selection_diverged() {
            return;
        }
        self.included_ids = self.synced_included_ids.clone();
        self.original_context_ids = self.synced_original_context_ids.clone();
        if self.error.as_deref() == Some(SELECTION_DIVERGENCE_ERROR) {
            self.error = None;
        }
    }

    pub fn regenerate_message(&mut self) {
        if self.action == ReviewActionKind::MarkReviewed {
            return;
        }
        let formatted = format_outgoing_message(
            &self.snapshot,
            self.action,
            &self.comments,
            &self.included_ids,
            &self.original_context_ids,
        );
        self.editor = build_editor(&formatted);
        self.synced_included_ids = self.included_ids.clone();
        self.synced_original_context_ids = self.original_context_ids.clone();
        self.message_edited = false;
        self.cache_invalidated_notice = None;
        self.error = None;
    }

    pub fn toggle_comment_at(&mut self, idx: usize) {
        if self.action == ReviewActionKind::MarkReviewed {
            return;
        }
        let Some(comment) = self.comments.get(idx).cloned() else {
            return;
        };
        if !self.included_ids.remove(&comment.id) {
            self.included_ids.insert(comment.id.clone());
            if comment.stale {
                self.original_context_ids.insert(comment.id);
            }
        } else {
            self.original_context_ids.remove(&comment.id);
        }
        if !self.message_edited {
            self.regenerate_message();
        } else if !self.selection_diverged()
            && self.error.as_deref() == Some(SELECTION_DIVERGENCE_ERROR)
        {
            self.error = None;
        }
    }

    pub fn excluded_comment_count(&self) -> usize {
        self.comments
            .iter()
            .filter(|c| !self.included_ids.contains(&c.id))
            .count()
    }

    pub fn stale_comment_count(&self) -> usize {
        self.comments.iter().filter(|c| c.stale).count()
    }

    pub fn stale_included_count(&self) -> usize {
        self.comments
            .iter()
            .filter(|c| {
                self.included_ids.contains(&c.id)
                    && (c.stale || self.original_context_ids.contains(&c.id))
            })
            .count()
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref notice) = self.focus_changed_notice {
            out.push(notice.clone());
        }
        if self.selection_diverged() {
            out.push(SELECTION_DIVERGENCE_WARNING.to_owned());
        }
        if let Some(ref notice) = self.cache_invalidated_notice {
            out.push(notice.clone());
        }
        if self.has_newer_changes {
            out.push(
                "Newer edits detected on disk — action remains bound to this frozen snapshot."
                    .into(),
            );
        }
        if matches!(
            self.action,
            ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed
        ) && self.unviewed_count > 0
        {
            out.push(format!(
                "{}/{} file(s) are still unviewed.",
                self.unviewed_count, self.total_files
            ));
        }
        let excluded = self.excluded_comment_count();
        if excluded > 0 {
            if self.action == ReviewActionKind::MarkReviewed {
                out.push(format!(
                    "{excluded} unsent comment(s) will be preserved locally (nothing sent)."
                ));
            } else {
                let stale_excluded = self
                    .comments
                    .iter()
                    .filter(|c| c.stale && !self.included_ids.contains(&c.id))
                    .count();
                if stale_excluded > 0 {
                    out.push(format!(
                        "{excluded} comment(s) excluded ({stale_excluded} stale) and preserved until resolved."
                    ));
                } else {
                    out.push(format!(
                        "{excluded} comment(s) excluded and preserved locally."
                    ));
                }
            }
        }
        let stale_in = self.stale_included_count();
        if stale_in > 0 {
            out.push(format!(
                "{stale_in} stale comment(s) explicitly included with original context."
            ));
        }
        out
    }

    fn try_submit(&mut self) -> PreviewOutcome {
        if self.selection_diverged() {
            self.error = Some(SELECTION_DIVERGENCE_ERROR.to_owned());
            return PreviewOutcome::Continue;
        }
        PreviewOutcome::Submit
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PreviewOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            return PreviewOutcome::Close;
        }
        if (ctrl && matches!(key.code, KeyCode::Char('s') | KeyCode::Enter))
            || (alt && key.code == KeyCode::Char('s'))
        {
            return self.try_submit();
        }
        if self.action == ReviewActionKind::MarkReviewed {
            return match key.code {
                KeyCode::Enter => PreviewOutcome::Submit,
                KeyCode::Up | KeyCode::Char('k') if !self.comments.is_empty() => {
                    self.selected_comment_idx = self.selected_comment_idx.saturating_sub(1);
                    PreviewOutcome::Continue
                }
                KeyCode::Down | KeyCode::Char('j') if !self.comments.is_empty() => {
                    self.selected_comment_idx =
                        (self.selected_comment_idx + 1).min(self.comments.len() - 1);
                    PreviewOutcome::Continue
                }
                _ => PreviewOutcome::Continue,
            };
        }

        if ctrl && key.code == KeyCode::Char('r') {
            self.regenerate_message();
            return PreviewOutcome::Continue;
        }
        if alt && key.code == KeyCode::Char('r') {
            self.revert_selection_to_synced();
            return PreviewOutcome::Continue;
        }
        if key.code == KeyCode::Tab {
            self.focus = match self.focus {
                PreviewFocus::Message => PreviewFocus::Comments,
                PreviewFocus::Comments => PreviewFocus::Message,
            };
            return PreviewOutcome::Continue;
        }

        if self.focus == PreviewFocus::Comments {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') if !self.comments.is_empty() => {
                    self.selected_comment_idx = self.selected_comment_idx.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') if !self.comments.is_empty() => {
                    self.selected_comment_idx =
                        (self.selected_comment_idx + 1).min(self.comments.len() - 1);
                }
                KeyCode::Char(' ') | KeyCode::Char('t') if !self.comments.is_empty() => {
                    self.toggle_comment_at(self.selected_comment_idx);
                }
                KeyCode::Enter => {
                    return self.try_submit();
                }
                _ => {}
            }
            return PreviewOutcome::Continue;
        }

        if key.code == KeyCode::Enter {
            self.editor.insert_newline();
            self.message_edited = true;
            self.error = None;
            return PreviewOutcome::Continue;
        }
        if self.editor.input(key) {
            self.message_edited = true;
            self.error = None;
        }
        PreviewOutcome::Continue
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let popup_w = area.width.saturating_sub(4).clamp(24, 96);
        let popup_h = area.height.saturating_sub(2).clamp(10, 32);
        let popup = centered_rect(area, popup_w, popup_h);
        frame.render_widget(Clear, popup);

        let action_name = action_label(self.action);
        let title = if self.immediate_comment_id.is_some() {
            format!(" {action_name} — Immediate Preview ")
        } else {
            format!(" {action_name} — Preview ")
        };
        let border_style = if self.error.is_some() {
            theme.error()
        } else if self.action == ReviewActionKind::RequestChanges {
            theme.warning()
        } else {
            theme.accent()
        };
        let title_style = if self.error.is_some() {
            theme.error()
        } else if self.action == ReviewActionKind::RequestChanges {
            theme.warning_bold()
        } else {
            theme.accent_bold()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(border_style)
            .title(Span::styled(title, title_style));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 6 || inner.width < 18 {
            return;
        }
        let w = inner.width as usize;

        let warnings = self.warnings();
        let warn_h = (warnings.len() as u16).min(4);
        let err_h = u16::from(self.error.is_some()) * 2;
        let comments_h = if self.comments.is_empty() {
            1u16
        } else {
            (self.comments.len() as u16 + 1).min(6)
        };
        let is_local_only = self.action == ReviewActionKind::MarkReviewed;

        let [
            meta_area,
            warn_area,
            err_area,
            comments_area,
            msg_area,
            hint_area,
        ] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(warn_h),
            Constraint::Length(err_h),
            Constraint::Length(comments_h),
            Constraint::Min(if is_local_only { 1 } else { 4 }),
            Constraint::Length(1),
        ])
        .areas(inner);

        let short_snap = short_snapshot_id(&self.snapshot_id);
        let destination = if is_local_only {
            "Local only — sends nothing to Thread"
        } else {
            "Destination (locked)"
        };
        let meta_lines = vec![
            Line::from(vec![
                Span::styled(format!("{destination}: "), theme.dim()),
                Span::styled(
                    truncate_to_width(
                        &format!(
                            "{} ({})",
                            one_line(&self.thread_title),
                            one_line(&self.thread_id)
                        ),
                        w.saturating_sub(24),
                    ),
                    theme.bold(),
                ),
            ]),
            Line::styled(
                truncate_to_width(
                    &format!(
                        "Snapshot: {short_snap} · {}",
                        one_line(&self.snapshot.comparison.baseline_label)
                    ),
                    w,
                ),
                theme.dim(),
            ),
            Line::styled(
                truncate_to_width(&baseline_advancement_note(&self.snapshot, self.action), w),
                if self.snapshot.comparison.is_full_review_eligible
                    && !self.snapshot.integrity.is_incomplete()
                    && !self.snapshot.files_truncated
                    && self.action != ReviewActionKind::SendFeedback
                {
                    theme.accent()
                } else {
                    theme.dim()
                },
            ),
        ];
        frame.render_widget(Paragraph::new(meta_lines), meta_area);

        if warn_h > 0 {
            let warn_lines: Vec<Line<'static>> = warnings
                .iter()
                .take(warn_h as usize)
                .map(|msg| Line::styled(truncate_to_width(&format!("! {msg}"), w), theme.warning()))
                .collect();
            frame.render_widget(Paragraph::new(warn_lines), warn_area);
        }

        if let Some(ref err) = self.error {
            let prefix = if err == SELECTION_DIVERGENCE_ERROR {
                ""
            } else {
                "Delivery rejected: "
            };
            frame.render_widget(
                Paragraph::new(format!("{prefix}{}", one_line(err)))
                    .style(theme.error())
                    .wrap(Wrap { trim: false }),
                err_area,
            );
        }

        let comments_header = if is_local_only {
            format!("Preserved comments ({}):", self.comments.len())
        } else {
            let inc = self.included_ids.len();
            let focus_tag = if self.focus == PreviewFocus::Comments {
                " [focused]"
            } else {
                ""
            };
            format!(
                "Comments ({inc}/{} included){focus_tag}:",
                self.comments.len()
            )
        };
        let mut c_lines = vec![Line::styled(
            truncate_to_width(&comments_header, w),
            theme.bold(),
        )];
        if !self.comments.is_empty() {
            let visible = comments_area.height.saturating_sub(1) as usize;
            let start = self
                .selected_comment_idx
                .saturating_sub(visible.saturating_sub(1));
            for (idx, c) in self.comments.iter().enumerate().skip(start).take(visible) {
                let checked = if is_local_only {
                    "keep"
                } else if self.included_ids.contains(&c.id) {
                    "send"
                } else {
                    "skip"
                };
                let stale_tag = if c.stale && self.included_ids.contains(&c.id) {
                    " [ORIGINAL CONTEXT]"
                } else if c.stale {
                    " [STALE]"
                } else {
                    ""
                };
                let active =
                    idx == self.selected_comment_idx && self.focus == PreviewFocus::Comments;
                let line = format!(
                    "{}[{checked}] {} ({}){stale_tag} {}",
                    if active { "› " } else { "  " },
                    one_line(&c.path),
                    format_anchor_tag(&c.anchor),
                    one_line(&c.body)
                );
                let style = if active {
                    theme.selected()
                } else if c.stale {
                    theme.warning()
                } else {
                    Style::default()
                };
                c_lines.push(Line::styled(truncate_to_width(&line, w), style));
            }
        }
        frame.render_widget(Paragraph::new(c_lines), comments_area);

        let diverged = self.selection_diverged();
        if is_local_only {
            frame.render_widget(
                Paragraph::new(truncate_to_width(
                    "Press Enter/Ctrl+S to mark reviewed locally (sends nothing). Esc cancels.",
                    w,
                ))
                .style(theme.accent_bold()),
                msg_area,
            );
        } else {
            let msg_title = if diverged {
                " Exact outgoing message [edits preserved — out of sync] "
            } else if self.focus == PreviewFocus::Message {
                " Exact outgoing message [editing] "
            } else {
                " Exact outgoing message (Tab to edit) "
            };
            let msg_block = Block::default()
                .borders(Borders::TOP)
                .border_style(if diverged {
                    theme.warning()
                } else if self.focus == PreviewFocus::Message {
                    theme.accent()
                } else {
                    theme.border()
                })
                .title(Span::styled(
                    msg_title,
                    if diverged {
                        theme.warning_bold()
                    } else {
                        theme.dim()
                    },
                ));
            let msg_inner = msg_block.inner(msg_area);
            frame.render_widget(msg_block, msg_area);
            frame.render_widget(&self.editor, msg_inner);
        }

        let hint = if is_local_only {
            "Enter/Ctrl+S finish locally (no send) · Esc cancel"
        } else if diverged {
            "Ctrl+R regen (replaces edits) · Alt+R keep edits (revert selection) · Tab switch · Esc cancel"
        } else if self.focus == PreviewFocus::Comments {
            "Space toggle send/skip · Tab edit text · Enter/Ctrl+S send · Ctrl+R regen · Esc cancel"
        } else {
            "Ctrl+S send now · Tab comments (incl. stale opt-in) · Ctrl+R regen · Esc cancel"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, w)).style(theme.dim()),
            hint_area,
        );
    }
}

fn build_editor(initial: &str) -> TextArea<'static> {
    let mut editor = TextArea::default();
    editor.set_cursor_line_style(Style::default());
    editor.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
    if !initial.is_empty() {
        editor.insert_str(initial);
        editor.move_cursor(CursorMove::Top);
        editor.move_cursor(CursorMove::Head);
    }
    editor
}
