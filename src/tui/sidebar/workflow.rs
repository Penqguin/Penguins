//! Read-only snapshot inspector for Sidebar Workflow rows (ADR-0014).
//!
//! Displays the Workflow currently tracked in [`SidebarSnapshot`] keyed by stable
//! `(env_id, id)` identity, issuing zero Hub requests or mutations.

use crate::one_line;
use crate::protocol::{AttentionState, EnvironmentKind, SidebarSnapshot, WorkflowSummary};
use crate::theme::{Theme, display_width, truncate_to_width};
use crate::tui::modals::{centered_rect, rect_contains};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

/// Optional local-only actions emitted by [`WorkflowInspector`] when enabled by capabilities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkflowInspectorAction {
    Show { env_id: String, run_id: String },
    Cancel { env_id: String, run_id: String },
    Resume { env_id: String, run_id: String },
}

/// Read-only inspection state for a single Workflow identified by `(env_id, id)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowInspector {
    env_id: String,
    workflow_id: String,
    summary: WorkflowSummary,
    env_label: Option<String>,
    env_is_remote: bool,
    env_connected: Option<bool>,
    removed: bool,
    local_actions_enabled: bool,
}

impl WorkflowInspector {
    pub fn from_snapshot(summary: WorkflowSummary, snapshot: &SidebarSnapshot) -> Self {
        let mut inspector = Self {
            env_id: summary.env_id.clone(),
            workflow_id: summary.id.clone(),
            summary,
            env_label: None,
            env_is_remote: false,
            env_connected: None,
            removed: false,
            local_actions_enabled: false,
        };
        inspector.sync_snapshot(snapshot);
        inspector
    }

    /// Enables local workflow action triggers (`[d]` show, `[c]` cancel, `[R]` resume).
    /// Remains disabled by default and is always ignored on remote or stale rows.
    pub fn set_local_actions_enabled(&mut self, enabled: bool) {
        self.local_actions_enabled = enabled;
    }

    pub fn can_trigger_local_actions(&self) -> bool {
        self.local_actions_enabled
            && self.env_id == "local"
            && !self.env_is_remote
            && !self.is_stale()
    }

    /// Refreshes inspected details from the latest snapshot by `(env_id, id)` identity.
    /// When the Workflow disappears, preserves the last-seen summary and marks it stale.
    pub fn sync_snapshot(&mut self, snapshot: &SidebarSnapshot) {
        if let Some(env) = snapshot.environments.iter().find(|e| e.id == self.env_id) {
            self.env_label = Some(env.label.clone());
            self.env_is_remote = matches!(env.kind, EnvironmentKind::Remote);
            self.env_connected = Some(env.connected);
        } else {
            self.env_label = None;
            self.env_is_remote = false;
            self.env_connected = None;
        }

        if let Some(live) = snapshot
            .workflows
            .iter()
            .find(|w| w.env_id == self.env_id && w.id == self.workflow_id)
        {
            self.summary = live.clone();
            self.removed = false;
        } else {
            self.removed = true;
        }
    }

    pub fn env_id(&self) -> &str {
        &self.env_id
    }

    pub fn workflow_id(&self) -> &str {
        &self.workflow_id
    }

    pub fn summary(&self) -> &WorkflowSummary {
        &self.summary
    }

    pub fn is_removed(&self) -> bool {
        self.removed
    }

    pub fn is_disconnected(&self) -> bool {
        self.env_connected == Some(false)
    }

    pub fn is_stale(&self) -> bool {
        self.removed || self.is_disconnected()
    }

    pub(super) fn popup_area(&self, area: Rect) -> Rect {
        centered_rect(area, 64, 14)
    }

    /// Handles a key while the inspector is open. Returns `Some(action)` when a capability-gated
    /// local action is requested, or `None` otherwise (read-only no-op).
    pub fn handle_action_key(&self, key: KeyEvent) -> Option<WorkflowInspectorAction> {
        if !self.can_trigger_local_actions() {
            return None;
        }
        let has_mod = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if has_mod {
            return None;
        }
        match key.code {
            KeyCode::Char('d') => Some(WorkflowInspectorAction::Show {
                env_id: self.env_id.clone(),
                run_id: self.workflow_id.clone(),
            }),
            KeyCode::Char('c') => Some(WorkflowInspectorAction::Cancel {
                env_id: self.env_id.clone(),
                run_id: self.workflow_id.clone(),
            }),
            KeyCode::Char('R') => Some(WorkflowInspectorAction::Resume {
                env_id: self.env_id.clone(),
                run_id: self.workflow_id.clone(),
            }),
            _ => None,
        }
    }

    /// Handles a key while the inspector is open. Returns `true` when it should dismiss.
    /// All other keys are consumed as read-only no-ops.
    pub(super) fn handle_key(&self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        matches!(
            key.code,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') if !ctrl && !alt && !super_key
        ) || matches!(key.code, KeyCode::Char('c') if ctrl && !alt && !super_key)
    }

    /// Handles a mouse event while the inspector is open. Returns `true` when a left-click
    /// lands outside the popup and should dismiss it.
    pub(super) fn handle_mouse(&self, mouse: MouseEvent, area: Rect) -> bool {
        let popup = self.popup_area(area);
        matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && !rect_contains(popup, mouse.column, mouse.row)
    }

    pub(super) fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let popup = self.popup_area(area);
        frame.render_widget(Clear, popup);

        let title = if self.is_stale() {
            " Workflow (stale) "
        } else {
            " Workflow (read-only) "
        };
        let border_style = if self.is_stale() {
            theme.warning()
        } else {
            theme.accent()
        };
        let title_style = if self.is_stale() {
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
        if inner.height < 2 || inner.width < 12 {
            return;
        }

        let [body_area, footer_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
        let w = body_area.width as usize;
        let max_rows = body_area.height as usize;

        let (env_base, env_state) = self.format_environment_parts();
        let env_inline = format!("{env_base} · {env_state}");
        let env_style = if self.is_disconnected() {
            theme.warning()
        } else {
            theme.bold()
        };
        let split_env_state = display_width("Env: ") + display_width(&env_inline) > w;

        let attention_label = attention_name(self.summary.attention);
        let attention_style = match self.summary.attention {
            AttentionState::Blocked => theme.warning_bold(),
            AttentionState::Failed => theme.error(),
            AttentionState::Working => theme.accent(),
            AttentionState::DoneUnread => theme.success(),
            AttentionState::Idle => theme.dim(),
        };

        // Keep each field on a single truncated line so long Title/ID/Env values never
        // wrap and push Status, Attention, or stale warnings below the viewport.
        let mut entries: Vec<(u8, Line<'static>)> = Vec::new();
        entries.push((
            1,
            field_line(
                "Title: ",
                &one_line(&self.summary.title),
                w,
                theme.dim(),
                theme.bold(),
            ),
        ));
        entries.push((
            3,
            field_line(
                "ID: ",
                &one_line(&self.workflow_id),
                w,
                theme.dim(),
                Style::default(),
            ),
        ));
        if split_env_state {
            entries.push((2, field_line("Env: ", &env_base, w, theme.dim(), env_style)));
            if self.is_disconnected() {
                entries.push((
                    0,
                    Line::styled(
                        truncate_to_width("! disconnected · stale", w),
                        theme.warning_bold(),
                    ),
                ));
            } else {
                entries.push((
                    2,
                    Line::styled(truncate_to_width(env_state, w), theme.dim()),
                ));
            }
        } else {
            entries.push((
                if self.is_disconnected() { 0 } else { 2 },
                field_line("Env: ", &env_inline, w, theme.dim(), env_style),
            ));
        }
        entries.push((
            0,
            field_line(
                "Status: ",
                &one_line(&self.summary.status),
                w,
                theme.dim(),
                Style::default(),
            ),
        ));
        entries.push((
            0,
            field_line(
                "Attention: ",
                attention_label,
                w,
                theme.dim(),
                attention_style,
            ),
        ));

        if self.removed {
            let full_removed = "! Removed from latest snapshot (stale data)";
            let removed_text = if display_width(full_removed) <= w {
                full_removed
            } else {
                "! Removed · stale"
            };
            entries.push((
                0,
                Line::styled(truncate_to_width(removed_text, w), theme.warning_bold()),
            ));
        }

        let full_hint = if self.can_trigger_local_actions() {
            "Local actions: d show · c cancel · R resume (or /workflows)"
        } else {
            "Read-only snapshot · use `penguins workflow` for CLI actions"
        };
        let hint_text = if display_width(full_hint) <= w {
            full_hint
        } else if self.can_trigger_local_actions() {
            "d show · c cancel · R resume"
        } else {
            "Read-only snapshot"
        };
        entries.push((
            4,
            Line::styled(truncate_to_width(hint_text, w), theme.dim()),
        ));

        // When height is tighter than the full set of lines, drop lowest-priority lines
        // (hint -> ID -> Env -> Title) so Status, Attention, and stale warnings stay visible.
        let mut drop_prio = 4u8;
        while entries.len() > max_rows {
            if let Some(pos) = entries.iter().position(|(prio, _)| *prio == drop_prio) {
                entries.remove(pos);
            } else if drop_prio > 0 {
                drop_prio -= 1;
            } else {
                break;
            }
        }
        let lines: Vec<Line<'static>> = entries.into_iter().map(|(_, line)| line).collect();

        frame.render_widget(Paragraph::new(lines), body_area);
        let footer_hint = if self.can_trigger_local_actions() {
            "d show · c cancel · R resume · Esc close"
        } else {
            "Esc / Enter / q close"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(footer_hint, footer_area.width as usize))
                .style(theme.dim()),
            footer_area,
        );
    }

    fn format_environment_parts(&self) -> (String, &'static str) {
        let env_id = one_line(&self.env_id);
        let remote = if self.env_is_remote { " [ssh]" } else { "" };
        let base = match &self.env_label {
            Some(label) => {
                let clean = one_line(label);
                if clean == env_id {
                    format!("{clean}{remote}")
                } else {
                    format!("{clean} ({env_id}){remote}")
                }
            }
            None => env_id,
        };
        let state = match self.env_connected {
            Some(true) => "connected",
            Some(false) => "disconnected · stale",
            None => "snapshot only",
        };
        (base, state)
    }
}

fn field_line(
    label: &'static str,
    value: &str,
    max_width: usize,
    label_style: Style,
    value_style: Style,
) -> Line<'static> {
    let label_w = display_width(label);
    let value_budget = max_width.saturating_sub(label_w);
    Line::from(vec![
        Span::styled(truncate_to_width(label, max_width), label_style),
        Span::styled(truncate_to_width(value, value_budget), value_style),
    ])
}

fn attention_name(state: AttentionState) -> &'static str {
    match state {
        AttentionState::Blocked => "Blocked",
        AttentionState::Failed => "Failed",
        AttentionState::Working => "Working",
        AttentionState::DoneUnread => "Done (unread)",
        AttentionState::Idle => "Idle",
    }
}
