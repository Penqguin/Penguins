//! In-pane alt-screen modals and inline Pending Request cards.
//!
//! # Contracts
//! - **Modal widgets:** Model + provider options picker, Worktree base/branch picker,
//!   Project switcher/register, Skills browser, Thread switcher (`--no-tmux`), Rename
//!   input, Archive/Delete confirmation (displaying active Companion shell job warnings
//!   and an **unchecked-by-default** clean-worktree removal checkbox), Help, and `Ctrl+P`
//!   Command Palette.
//! - **Sanitization:** Untrusted server/git/filesystem strings are sanitized via [`crate::one_line`]
//!   and [`crate::terminal_text`] before rendering into terminal widgets.
//! - **Inline [`PendingRequestCard`]:** Renders approval decisions and multi-step/multi-select
//!   user input questions inline above the Composer; pressing `Esc` defers the request by
//!   its ID without clearing the Composer Draft (ADR-0003).

mod desktop_tools;
mod dialogs;
mod list_pickers;
mod pending_request;
mod project_ops;
mod usage;
mod workflow;
mod workspace_pickers;

pub use desktop_tools::{DesktopToolKind, DesktopToolsAction, DesktopToolsModal, GitViewTab};
pub use dialogs::{ArchiveDeleteModal, CommandPaletteModal, HelpModal, RenameThreadModal};
pub use list_pickers::{SkillPickerModal, ThreadPickerModal};
pub use pending_request::{PendingRequestCard, RequestCardOutcome};
pub use project_ops::{ProjectOpsAction, ProjectOpsModal};
pub use usage::UsageModal;
pub use workflow::{WorkflowModal, WorkflowModalAction};
pub use workspace_pickers::{ModelPickerModal, ProjectPickerModal, WorktreePickerModal};

use crate::protocol::{AttentionState, WorkspaceTarget};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::widgets::Clear;

use crate::protocol::ModelSelection;
use crate::theme::Theme;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectModalChoice {
    Open { env_id: String, project_id: String },
    RegisterCwd { env_id: String, path: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    NewThread,
    SwitchThread,
    OpenTree,
    ToggleSidebar,
    ToggleSideChat,
    NewSideChat,
    SelectModel,
    SelectSkill,
    SwitchProject,
    ManageProjects,
    RegisterCwd,
    ShowWorkflows,
    ShowGit,
    ShowSettings,
    ShowTheme,
    ShowUsage,
    OpenShell,
    OpenActivitySplit,
    OpenReview,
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
    Branch(String),
    Project(ProjectModalChoice),
    Skill(String),
    Thread {
        env_id: String,
        thread_id: String,
    },
    SideChat {
        env_id: String,
        parent_thread_id: String,
        side_chat_id: String,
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
    UsageRequest {
        kind: crate::env::local_cli::UsageKind,
        since: Option<String>,
        until: Option<String>,
    },
    ProjectOpsAction(ProjectOpsAction),
    WorkflowAction(WorkflowModalAction),
    DesktopToolsAction(DesktopToolsAction),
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
    pub parent_thread_id: Option<String>,
    pub is_side_chat: bool,
}

#[allow(clippy::large_enum_variant)]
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
    Usage(UsageModal),
    ProjectOps(ProjectOpsModal),
    Workflow(WorkflowModal),
    DesktopTools(DesktopToolsModal),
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
            Self::Usage(m) => m.handle_key(key),
            Self::ProjectOps(m) => m.handle_key(key),
            Self::Workflow(m) => m.handle_key(key),
            Self::DesktopTools(m) => m.handle_key(key),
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
        if let Self::Usage(m) = self {
            return m.handle_mouse(mouse, popup);
        }
        if let Self::ProjectOps(m) = self {
            return m.handle_mouse(mouse, popup);
        }
        if let Self::Workflow(m) = self {
            return m.handle_mouse(mouse, popup);
        }
        if let Self::DesktopTools(m) = self {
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
            Self::Usage(_) => (84, 24),
            Self::ProjectOps(_) => (82, 22),
            Self::Workflow(_) => (86, 24),
            Self::DesktopTools(_) => (86, 24),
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
            Self::Usage(m) => m.render(popup, frame, theme),
            Self::ProjectOps(m) => m.render(popup, frame, theme),
            Self::Workflow(m) => m.render(popup, frame, theme),
            Self::DesktopTools(m) => m.render(popup, frame, theme),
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

pub(super) fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

pub(super) fn fuzzy_rank(haystack: &str, needle: &str) -> Option<u8> {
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

pub(super) fn clean_filter_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

pub(super) enum ListKeyAction {
    Cancel,
    Submit,
    FilterChanged,
    Continue,
}

pub(super) fn handle_filter_list_key(
    key: KeyEvent,
    filtered_len: usize,
    selected: &mut usize,
    filter: &mut String,
) -> ListKeyAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => ListKeyAction::Cancel,
        KeyCode::Char('c') if ctrl => ListKeyAction::Cancel,
        KeyCode::Up => {
            if filtered_len > 0 {
                *selected = if *selected == 0 {
                    filtered_len - 1
                } else {
                    *selected - 1
                };
            }
            ListKeyAction::Continue
        }
        KeyCode::Down => {
            if filtered_len > 0 {
                *selected = (*selected + 1) % filtered_len;
            }
            ListKeyAction::Continue
        }
        KeyCode::Enter => ListKeyAction::Submit,
        KeyCode::Backspace => {
            filter.pop();
            ListKeyAction::FilterChanged
        }
        KeyCode::Char(c)
            if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() =>
        {
            filter.push(c);
            ListKeyAction::FilterChanged
        }
        _ => ListKeyAction::Continue,
    }
}
