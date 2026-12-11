//! Alt-screen Thread pane state machine, viewport renderer, and event loop (ADR-0004).
//!
//! # Contracts & Invariants
//! - **Mouse & copy ergonomics:** Mouse capture is enabled by default (`Config::mouse`)
//!   with smooth wheel scrolling, click-to-expand inline activity cells, and `y`/`Y`/`Ctrl+Y`
//!   clipboard copy via OSC 52 + local clipboard fallback.
//! - **Unread clearing:** Emits `ThreadCommand::ReportFocusAtBottom` when the pane is
//!   focused at the bottom of a `DoneUnread` transcript; when scrolled up, holds scroll
//!   position and shows a `↓ New messages` badge instead of yanking the viewport.
//! - **Draft & ADR-0003 safety:** Keeps per-thread unsent Drafts across thread switches,
//!   surfaces pending approvals/questions inline, and defers on `Esc` by `request_id`
//!   without losing the Draft.

use crate::clipboard::{Clipboard, LocalClipboard};
use crate::commands::Command;
use crate::config::Config;
use crate::files::FileIndex;
use crate::files::{relative_path, shorten_path};
use crate::markdown;
use crate::models::format_model_selection;
use crate::protocol::{
    ActivityEntry, ActivityEntryKind, AttentionState, BranchInfo, CreateThreadSpec, HubClient,
    HubEvent, HubRequest, HubResponse, ModelCatalogEntry, RequestDispatchResult,
    SidebarProjectNode, ThreadCommand, ThreadSnapshotData, TranscriptMessage, WorkspaceTarget,
};
use crate::requests::{PendingRequests, Response};
use crate::skills::SkillIndex;
use crate::theme::{Theme, display_width, spinner_frame, truncate_to_width, wrap_styled_line};
use crate::tui::TerminalSession;
use crate::tui::composer::{ComposerAction, ComposerState, NewThreadOptions};
use crate::tui::modals::{
    ArchiveDeleteModal, CommandPaletteModal, HelpModal, Modal, ModalOutcome, ModalResult,
    ModelPickerModal, PaletteAction, PendingRequestCard, ProjectModalChoice, ProjectPickerModal,
    RenameThreadModal, RequestCardOutcome, SkillPickerModal, ThreadPickerItem, ThreadPickerModal,
    WorktreePickerModal,
};
use crate::{one_line, terminal_text};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SCROLL_STEP_LINES: usize = 3;
const TOAST_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneFocus {
    Composer,
    Transcript,
    RequestCard,
}

struct RenderedItem {
    activity_id: Option<String>,
    copy_text: String,
    code_blocks: Vec<String>,
    is_assistant: bool,
    lines: Vec<Line<'static>>,
}

#[derive(Clone, Debug)]
struct ItemHitbox {
    y_start: u16,
    y_end: u16,
    item_idx: usize,
    activity_id: Option<String>,
}

struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct ThreadPane {
    pub pane_id: String,
    pub env_id: String,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
    pub project_root: String,
    pub snapshot: Option<ThreadSnapshotData>,
    pub models: Vec<ModelCatalogEntry>,
    pub projects: Vec<SidebarProjectNode>,
    pub branches: Vec<BranchInfo>,
    pub composer: ComposerState,
    pub focus: PaneFocus,
    pub scroll_from_bottom: usize,
    pub has_new_messages: bool,
    pub expanded_activity: BTreeSet<String>,
    pub focused_item_idx: Option<usize>,
    pub request_card: Option<PendingRequestCard>,
    pub modal: Option<Modal>,
    pub mouse_enabled: bool,
    pub in_tmux: bool,
    pub standalone_mode: bool,
    pub theme: Theme,
    pub should_quit: bool,

    drafts: HashMap<Option<String>, String>,
    pending_requests: PendingRequests,
    saved_pending_response: Option<(String, Response)>,
    file_index: FileIndex,
    skill_index: SkillIndex,
    status_toast: Option<(String, Instant)>,
    last_message_signature: (usize, usize),
    reported_unread_for: Option<String>,
    clipboard: Clipboard,
    osc52_sink: Option<Arc<Mutex<Vec<u8>>>>,
    started_at: Instant,

    last_area: Rect,
    transcript_area: Rect,
    composer_area: Rect,
    new_messages_badge_area: Rect,
    item_hitboxes: Vec<ItemHitbox>,
    rendered_items_cache: Vec<RenderedItem>,
    total_wrapped_lines: usize,
    viewport_height: usize,
}

impl ThreadPane {
    pub fn new(
        pane_id: String,
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        config: &Config,
    ) -> Self {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default();
        let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
        let mut composer = ComposerState::new();
        if thread_id.is_none() {
            composer.enter_new_thread_mode(NewThreadOptions::default());
        }
        Self {
            pane_id,
            env_id,
            thread_id,
            project_id,
            project_root: cwd.clone(),
            snapshot: None,
            models: Vec::new(),
            projects: Vec::new(),
            branches: Vec::new(),
            composer,
            focus: PaneFocus::Composer,
            scroll_from_bottom: 0,
            has_new_messages: false,
            expanded_activity: BTreeSet::new(),
            focused_item_idx: None,
            request_card: None,
            modal: None,
            mouse_enabled: config.mouse,
            in_tmux,
            standalone_mode: false,
            theme: Theme::detect(),
            should_quit: false,
            drafts: HashMap::new(),
            pending_requests: PendingRequests::default(),
            saved_pending_response: None,
            file_index: FileIndex::new(cwd.clone()),
            skill_index: SkillIndex::new(cwd, None),
            status_toast: None,
            last_message_signature: (0, 0),
            reported_unread_for: None,
            clipboard: Clipboard::new(),
            osc52_sink: None,
            started_at: Instant::now(),
            last_area: Rect::default(),
            transcript_area: Rect::default(),
            composer_area: Rect::default(),
            new_messages_badge_area: Rect::default(),
            item_hitboxes: Vec::new(),
            rendered_items_cache: Vec::new(),
            total_wrapped_lines: 0,
            viewport_height: 1,
        }
    }

    /// Overrides the OSC 52 byte sink and local clipboard fallback adapter.
    pub fn set_clipboard_sink(
        &mut self,
        fallback: Box<dyn LocalClipboard>,
        osc52_sink: Arc<Mutex<Vec<u8>>>,
        in_tmux: bool,
    ) {
        self.clipboard = Clipboard::with_fallback(fallback);
        self.osc52_sink = Some(osc52_sink);
        self.in_tmux = in_tmux;
    }

    pub fn toast(&self) -> Option<&str> {
        self.status_toast
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(msg, _)| msg.as_str())
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + TOAST_TTL));
    }

    pub fn sync_initial(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        let resp = client.request(HubRequest::SubscribeThread {
            pane_id: self.pane_id.clone(),
            env_id: self.env_id.clone(),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
        })?;
        if let HubResponse::Thread(Some(snap)) = resp {
            self.apply_snapshot(snap);
            self.maybe_report_focus_at_bottom(client);
        } else if let HubResponse::Error(err) = resp {
            self.set_toast(err);
        }

        if let Ok(HubResponse::Models(models)) = client.request(HubRequest::ListModels {
            env_id: self.env_id.clone(),
        }) {
            self.models = models;
            if self.composer.new_thread_mode && self.composer.new_options.model.is_none() {
                self.composer.new_options.model =
                    self.models.first().map(crate::models::default_selection);
            }
        }
        if let Ok(HubResponse::Projects(projects)) = client.request(HubRequest::ListProjects {
            env_id: self.env_id.clone(),
        }) {
            if self.thread_id.is_none()
                && let Some(pid) = &self.project_id
                && let Some(project) = projects.iter().find(|p| p.id == *pid)
            {
                self.project_root = project.workspace_root.clone();
                self.file_index.set_root(self.project_root.clone());
                self.skill_index
                    .set_context(self.project_root.clone(), None);
            }
            self.projects = projects;
        }
        Ok(())
    }

    pub fn apply_snapshot(&mut self, snap: ThreadSnapshotData) {
        let new_sig = (
            snap.messages.len(),
            snap.messages.last().map_or(0, |m| m.text.len()),
        );
        if self.scroll_from_bottom > 0
            && self
                .snapshot
                .as_ref()
                .is_some_and(|prev| prev.meta.thread_id == snap.meta.thread_id)
            && new_sig != self.last_message_signature
        {
            self.has_new_messages = true;
        }
        self.last_message_signature = new_sig;

        if self.thread_id.as_deref() != Some(&snap.meta.thread_id) {
            self.thread_id = Some(snap.meta.thread_id.clone());
            self.scroll_from_bottom = 0;
            self.has_new_messages = false;
            self.focused_item_idx = None;
            self.reported_unread_for = None;
        }
        self.env_id = snap.meta.env_id.clone();
        self.project_id = Some(snap.meta.project_id.clone());
        if !snap.project_root.is_empty() && self.project_root != snap.project_root {
            self.project_root = snap.project_root.clone();
            self.file_index.set_root(self.project_root.clone());
            self.skill_index.set_context(
                self.project_root.clone(),
                snap.meta.model.as_ref().map(|m| m.instance_id.clone()),
            );
        }

        if self.composer.new_thread_mode && !snap.meta.thread_id.is_empty() {
            self.composer.exit_new_thread_mode();
        }

        if snap.attention.state != AttentionState::DoneUnread {
            self.reported_unread_for = None;
        }

        // Sync deferred request IDs from Hub attention metadata.
        for deferred_id in &snap.attention.deferred_request_ids {
            self.pending_requests
                .defer(&snap.meta.thread_id, deferred_id);
        }

        // Sync inline pending request card.
        if let Some(card) = &self.request_card {
            let still_present = snap
                .pending_requests
                .iter()
                .any(|r| r.id() == card.request_id());
            if !still_present {
                self.request_card = None;
                if self.focus == PaneFocus::RequestCard {
                    self.focus = PaneFocus::Composer;
                }
            }
        }
        if self.request_card.is_none()
            && let Some(req) = self
                .pending_requests
                .automatic(&snap.meta.thread_id, &snap.pending_requests)
                .cloned()
        {
            self.request_card = Some(PendingRequestCard::from_request(&req));
            self.focus = PaneFocus::RequestCard;
        }

        self.snapshot = Some(snap);
    }

    pub fn switch_thread(
        &mut self,
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let prev_key = self.thread_id.clone();
        self.drafts.insert(prev_key, self.composer.text());

        self.env_id = env_id.clone();
        self.thread_id = thread_id.clone();
        if project_id.is_some() {
            self.project_id = project_id.clone();
        }
        self.request_card = None;
        self.modal = None;
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        self.focused_item_idx = None;
        self.reported_unread_for = None;

        let restored = self.drafts.get(&thread_id).cloned().unwrap_or_default();
        self.composer.set_draft(&restored);
        if thread_id.is_none() {
            if let Some(pid) = &self.project_id
                && let Some(project) = self.projects.iter().find(|p| p.id == *pid)
            {
                self.project_root = project.workspace_root.clone();
                self.file_index.set_root(self.project_root.clone());
                self.skill_index
                    .set_context(self.project_root.clone(), None);
            }
            let defaults = self.default_new_thread_options();
            self.composer.enter_new_thread_mode(defaults);
            self.snapshot = None;
            self.focus = PaneFocus::Composer;
            let _ = client.request(HubRequest::SubscribeThread {
                pane_id: self.pane_id.clone(),
                env_id,
                thread_id: None,
                project_id,
            });
            return Ok(());
        } else {
            self.composer.exit_new_thread_mode();
        }

        let resp = client.request(HubRequest::SubscribeThread {
            pane_id: self.pane_id.clone(),
            env_id,
            thread_id,
            project_id,
        })?;
        match resp {
            HubResponse::Thread(Some(snap)) => {
                self.apply_snapshot(snap);
                self.maybe_report_focus_at_bottom(client);
            }
            HubResponse::Thread(None) => {
                self.snapshot = None;
            }
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
        self.focus = PaneFocus::Composer;
        Ok(())
    }

    pub fn apply_hub_event(
        &mut self,
        event: HubEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match event {
            HubEvent::ThreadUpdated(snap) => {
                // Only apply incremental updates matching our bound (env_id, thread_id) so a
                // pane sitting in `/new` draft mode (`thread_id == None`) is never hijacked.
                let matches_current = self
                    .thread_id
                    .as_deref()
                    .is_some_and(|id| id == snap.meta.thread_id && self.env_id == snap.meta.env_id);
                if matches_current {
                    self.apply_snapshot(snap);
                    self.maybe_report_focus_at_bottom(client);
                }
            }
            HubEvent::SwitchPaneTarget {
                env_id,
                thread_id,
                project_id,
            } => {
                self.switch_thread(env_id, thread_id, project_id, client)?;
            }
            HubEvent::SidebarUpdated(sidebar) => {
                self.projects = sidebar.projects;
            }
            HubEvent::Notice(msg) | HubEvent::Error(msg) => {
                self.set_toast(msg);
            }
            HubEvent::Shutdown => {
                self.should_quit = true;
            }
        }
        Ok(())
    }

    pub fn maybe_report_focus_at_bottom(&mut self, client: &mut dyn HubClient) {
        if self.scroll_from_bottom != 0 || self.modal.is_some() {
            return;
        }
        let Some(snap) = &self.snapshot else {
            return;
        };
        if snap.attention.state != AttentionState::DoneUnread {
            return;
        }
        if self.reported_unread_for.as_deref() == Some(&snap.meta.thread_id) {
            return;
        }
        self.reported_unread_for = Some(snap.meta.thread_id.clone());
        let _ = client.request(HubRequest::ThreadCommand(
            ThreadCommand::ReportFocusAtBottom {
                env_id: snap.meta.env_id.clone(),
                thread_id: snap.meta.thread_id.clone(),
            },
        ));
    }

    pub fn handle_paste(&mut self, pasted: &str) {
        if self.modal.is_none() && self.focus == PaneFocus::Composer {
            self.composer.handle_paste(pasted);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, client: &mut dyn HubClient) -> Result<(), String> {
        // 1. Active modal intercepts keys first (preserving Composer Draft).
        if let Some(modal) = &mut self.modal {
            match modal.handle_key(key) {
                ModalOutcome::Continue => return Ok(()),
                ModalOutcome::Cancel => {
                    self.modal = None;
                    return Ok(());
                }
                ModalOutcome::Submit(result) => {
                    self.modal = None;
                    return self.apply_modal_result(result, client);
                }
            }
        }

        // 2. Inline pending request card (ADR-0003).
        if let Some(card) = &mut self.request_card
            && self.focus == PaneFocus::RequestCard
        {
            match card.handle_key(key) {
                RequestCardOutcome::Continue => return Ok(()),
                RequestCardOutcome::Defer => {
                    let req_id = card.request_id().to_owned();
                    self.request_card = None;
                    self.focus = PaneFocus::Composer;
                    if let Some(tid) = self.thread_id.clone() {
                        self.pending_requests.defer(&tid, &req_id);
                        let _ = client.request(HubRequest::ThreadCommand(
                            ThreadCommand::DeferRequest {
                                env_id: self.env_id.clone(),
                                thread_id: tid,
                                request_id: req_id,
                            },
                        ));
                    }
                    self.set_toast("Deferred request (draft kept; /requests to reopen)");
                    return Ok(());
                }
                RequestCardOutcome::Submit(response) => {
                    let req_id = card.request_id().to_owned();
                    return self.dispatch_request_response(&req_id, response, client);
                }
                RequestCardOutcome::Retry => {
                    if let Some((req_id, response)) = self.saved_pending_response.clone() {
                        return self.dispatch_request_response(&req_id, response, client);
                    }
                    self.request_card = None;
                    self.focus = PaneFocus::Composer;
                    return Ok(());
                }
            }
        }

        // 3. Transcript navigation keys when PgUp/PgDn or Transcript focus is active.
        if self.focus == PaneFocus::Transcript {
            return self.handle_transcript_key(key, client);
        }

        // Even while Composer is focused, PgUp / PgDn / Ctrl+Y / Alt+Up work smoothly.
        match key.code {
            KeyCode::PageUp => {
                self.scroll_up(self.viewport_height.saturating_sub(2).max(3));
                return Ok(());
            }
            KeyCode::PageDown => {
                self.scroll_down(self.viewport_height.saturating_sub(2).max(3), client);
                return Ok(());
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_last_assistant_reply();
                return Ok(());
            }
            _ => {}
        }

        // 4. Composer keys.
        let project_open = self.project_id.is_some() || !self.project_root.is_empty();
        let running = self.snapshot.as_ref().is_some_and(|s| {
            s.meta.active_run_id.is_some() || s.attention.state == AttentionState::Working
        });
        let queued = self
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        let root = self.project_root.clone();

        let action = self.composer.handle_key(
            key,
            project_open,
            &root,
            running,
            queued,
            &mut self.file_index,
            &mut self.skill_index,
        );
        self.handle_composer_action(action, client)
    }

    fn handle_transcript_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('i') | KeyCode::Tab => {
                self.focus = PaneFocus::Composer;
                self.focused_item_idx = None;
            }
            KeyCode::Char('p') if ctrl => {
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::new()));
            }
            KeyCode::Char('t') if ctrl => self.open_thread_picker(client)?,
            KeyCode::Char('o') if ctrl => self.open_activity_split(client)?,
            KeyCode::Char('g') if !ctrl => {
                let max_scroll = self
                    .total_wrapped_lines
                    .saturating_sub(self.viewport_height);
                self.scroll_from_bottom = max_scroll;
                if !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(0);
                }
            }
            KeyCode::Char('G') => {
                self.scroll_to_bottom(client);
                if !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(self.rendered_items_cache.len() - 1);
                }
            }
            KeyCode::PageUp => self.scroll_up(self.viewport_height.saturating_sub(2).max(3)),
            KeyCode::PageDown => {
                self.scroll_down(self.viewport_height.saturating_sub(2).max(3), client)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !self.rendered_items_cache.is_empty() {
                    let next = match self.focused_item_idx {
                        Some(0) | None => 0,
                        Some(i) => i - 1,
                    };
                    self.focused_item_idx = Some(next);
                }
                self.scroll_up(SCROLL_STEP_LINES);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.rendered_items_cache.is_empty() {
                    let max_idx = self.rendered_items_cache.len() - 1;
                    let next = match self.focused_item_idx {
                        Some(i) => (i + 1).min(max_idx),
                        None => max_idx,
                    };
                    self.focused_item_idx = Some(next);
                }
                self.scroll_down(SCROLL_STEP_LINES, client);
            }
            KeyCode::Enter | KeyCode::Char('o') if !ctrl => {
                if let Some(idx) = self.focused_item_idx
                    && let Some(item) = self.rendered_items_cache.get(idx)
                    && let Some(act_id) = &item.activity_id
                {
                    let id = act_id.clone();
                    if !self.expanded_activity.remove(&id) {
                        self.expanded_activity.insert(id);
                    }
                } else {
                    self.focus = PaneFocus::Composer;
                }
            }
            KeyCode::Char('y') => self.copy_focused_or_last(false),
            KeyCode::Char('Y') => self.copy_focused_or_last(true),
            _ => {}
        }
        Ok(())
    }

    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        if !self.mouse_enabled {
            return Ok(());
        }
        if let Some(modal) = &mut self.modal {
            let area = if self.last_area.width > 0 && self.last_area.height > 0 {
                self.last_area
            } else {
                Rect::new(0, 0, 120, 40)
            };
            match modal.handle_mouse(mouse, area) {
                ModalOutcome::Cancel => {
                    self.modal = None;
                }
                ModalOutcome::Submit(res) => {
                    self.modal = None;
                    self.apply_modal_result(res, client)?;
                }
                ModalOutcome::Continue => {}
            }
            return Ok(());
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_up(SCROLL_STEP_LINES);
            }
            MouseEventKind::ScrollDown => {
                self.scroll_down(SCROLL_STEP_LINES, client);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let col = mouse.column;
                let row = mouse.row;
                if rect_contains(self.new_messages_badge_area, col, row) {
                    self.scroll_to_bottom(client);
                    return Ok(());
                }
                if rect_contains(self.composer_area, col, row) {
                    self.focus = PaneFocus::Composer;
                    let queued = self
                        .snapshot
                        .as_ref()
                        .map(|s| s.queued_messages.as_slice())
                        .unwrap_or(&[]);
                    let action = self.composer.handle_mouse(mouse, queued);
                    return self.handle_composer_action(action, client);
                }
                if rect_contains(self.transcript_area, col, row) {
                    self.focus = PaneFocus::Transcript;
                    for hitbox in &self.item_hitboxes {
                        if row >= hitbox.y_start && row < hitbox.y_end {
                            self.focused_item_idx = Some(hitbox.item_idx);
                            if let Some(act_id) = &hitbox.activity_id {
                                let id = act_id.clone();
                                if !self.expanded_activity.remove(&id) {
                                    self.expanded_activity.insert(id);
                                }
                            }
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_composer_action(
        &mut self,
        action: ComposerAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match action {
            ComposerAction::None => {}
            ComposerAction::Notice(msg) => self.set_toast(msg),
            ComposerAction::Quit => self.should_quit = true,
            ComposerAction::FocusTranscript => {
                self.focus = PaneFocus::Transcript;
                if self.focused_item_idx.is_none() && !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(self.rendered_items_cache.len() - 1);
                }
            }
            ComposerAction::OpenPalette => {
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::new()));
            }
            ComposerAction::OpenThreads => self.open_thread_picker(client)?,
            ComposerAction::OpenActivity => self.open_activity_split(client)?,
            ComposerAction::OpenWorktreePicker => self.open_worktree_picker(client)?,
            ComposerAction::OpenModelPicker => self.open_model_picker(client)?,
            ComposerAction::CycleRuntimeMode => {
                if !self.composer.new_thread_mode
                    && let Some(snap) = &self.snapshot
                {
                    let next = snap.meta.runtime_mode.next();
                    client.request(HubRequest::ThreadCommand(ThreadCommand::SetRuntimeMode {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        mode: next,
                    }))?;
                }
            }
            ComposerAction::ToggleInteractionMode => {
                if !self.composer.new_thread_mode
                    && let Some(snap) = &self.snapshot
                {
                    let next = snap.meta.interaction_mode.toggle();
                    client.request(HubRequest::ThreadCommand(
                        ThreadCommand::SetInteractionMode {
                            env_id: self.env_id.clone(),
                            thread_id: snap.meta.thread_id.clone(),
                            mode: next,
                        },
                    ))?;
                }
            }
            ComposerAction::SubmitPrompt(prompt) => {
                // ADR-0003: attempting to send a Draft while a pending/deferred request exists
                // reopens that request card without losing the user's Draft.
                if let Some(snap) = &self.snapshot
                    && !snap.pending_requests.is_empty()
                {
                    self.composer.restore_last_draft(&prompt);
                    self.reopen_pending_request();
                    return Ok(());
                }
                let Some(tid) = self.thread_id.clone() else {
                    let options = self.composer.new_options.clone();
                    return self.create_thread_and_send(prompt, options, client);
                };
                self.scroll_to_bottom(client);
                match client.request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
                    env_id: self.env_id.clone(),
                    thread_id: tid,
                    text: prompt.clone(),
                })) {
                    Ok(HubResponse::Error(err)) => {
                        self.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Send failed (draft preserved): {err}"));
                    }
                    Err(err) => {
                        self.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Hub disconnected (draft preserved): {err}"));
                    }
                    Ok(_) => {}
                }
            }
            ComposerAction::CreateThread { prompt, options } => {
                self.create_thread_and_send(prompt, options, client)?;
            }
            ComposerAction::SaveQueuedEdit { message_id, text } => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::EditQueued {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        message_id,
                        text,
                    }))?;
                    self.set_toast("Updated queued follow-up");
                }
            }
            ComposerAction::CancelQueued { message_id } => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::CancelQueued {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        message_id,
                    }))?;
                    self.set_toast("Cancelled queued follow-up");
                }
            }
            ComposerAction::ResumeQueue => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::ResumeQueue {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                    }))?;
                    self.set_toast("Resumed held follow-up queue");
                }
            }
            ComposerAction::InterruptTurn => {
                if let Some(snap) = &self.snapshot
                    && let Some(run_id) = snap.meta.active_run_id.clone()
                {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::InterruptTurn {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        run_id,
                        hold_queue: true,
                    }))?;
                    self.set_toast("Interrupting active turn…");
                }
            }
            ComposerAction::UnknownCommand(cmd) => {
                self.set_toast(format!("Unknown command {cmd} (try /help)"));
            }
            ComposerAction::SlashCommand { command, argument } => {
                self.handle_slash_command(command, argument, client)?;
            }
        }
        Ok(())
    }

    fn handle_slash_command(
        &mut self,
        command: Command,
        argument: String,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match command {
            Command::New => {
                let defaults = self.default_new_thread_options();
                let prev_key = self.thread_id.clone();
                if prev_key.is_some() {
                    self.drafts.insert(prev_key, self.composer.text());
                }
                self.thread_id = None;
                self.snapshot = None;
                self.request_card = None;
                self.saved_pending_response = None;
                self.focus = PaneFocus::Composer;
                self.composer.enter_new_thread_mode(defaults);
                let _ = client.request(HubRequest::SubscribeThread {
                    pane_id: self.pane_id.clone(),
                    env_id: self.env_id.clone(),
                    thread_id: None,
                    project_id: self.project_id.clone(),
                });
                self.set_toast("New thread mode: configure pills or type your prompt");
            }
            Command::Threads => self.open_thread_picker(client)?,
            Command::Thread => {
                self.open_thread_picker(client)?;
            }
            Command::Project => {
                if argument.is_empty() {
                    self.open_project_picker(client)?;
                } else {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                        env_id: self.env_id.clone(),
                        path: argument,
                    }))?;
                }
            }
            Command::AddProject => {
                let cwd = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| self.project_root.clone());
                client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                    env_id: self.env_id.clone(),
                    path: cwd,
                }))?;
                self.set_toast("Registered current directory");
            }
            Command::Model => self.open_model_picker(client)?,
            Command::Skills => {
                let skills = self.skill_index.all().to_vec();
                self.modal = Some(Modal::SkillPicker(SkillPickerModal::new(skills)));
            }
            Command::Activity => self.open_activity_split(client)?,
            Command::Requests => self.reopen_pending_request(),
            Command::Refresh => {
                let _ = self.sync_initial(client);
                self.set_toast("Refreshed transcript");
            }
            Command::Stop => {
                self.handle_composer_action(ComposerAction::InterruptTurn, client)?;
            }
            Command::Status => {
                if let Some(snap) = &self.snapshot {
                    let model = snap
                        .meta
                        .model
                        .as_ref()
                        .map(|m| format_model_selection(m, &self.models))
                        .unwrap_or_else(|| "default".into());
                    self.set_toast(format!(
                        "{} · {} · {}",
                        one_line(&snap.meta.title),
                        snap.attention.state.label(),
                        model
                    ));
                } else {
                    self.set_toast("New thread (not yet started)");
                }
            }
            Command::Clear => {
                self.scroll_to_bottom(client);
            }
            Command::Help => {
                self.modal = Some(Modal::Help(HelpModal));
            }
            Command::Quit => {
                self.should_quit = true;
            }
        }
        Ok(())
    }

    fn apply_modal_result(
        &mut self,
        result: ModalResult,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match result {
            ModalResult::Model(selection) => {
                if self.composer.new_thread_mode {
                    self.composer.new_options.model = Some(selection);
                } else if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::SetModel {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        model: selection,
                    }))?;
                }
            }
            ModalResult::Worktree(target) => {
                self.composer.new_options.workspace = target;
            }
            ModalResult::Project(choice) => match choice {
                ProjectModalChoice::Open { env_id, project_id } => {
                    self.switch_thread(env_id, None, Some(project_id), client)?;
                }
                ProjectModalChoice::RegisterCwd { env_id, path } => {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                        env_id,
                        path,
                    }))?;
                    self.set_toast("Registered project directory");
                }
            },
            ModalResult::Skill(name) => {
                self.composer.composer.append_skill(&name);
                self.focus = PaneFocus::Composer;
            }
            ModalResult::Thread { env_id, thread_id } => {
                self.switch_thread(env_id, Some(thread_id), self.project_id.clone(), client)?;
            }
            ModalResult::Rename {
                env_id,
                thread_id,
                title,
            } => {
                match client.request(HubRequest::ThreadCommand(ThreadCommand::RenameThread {
                    env_id,
                    thread_id,
                    title,
                }))? {
                    HubResponse::Error(err) => self.set_toast(err),
                    _ => self.set_toast("Renamed thread"),
                }
            }
            ModalResult::ArchiveDelete {
                env_id,
                thread_id,
                delete,
                remove_clean_worktree,
            } => {
                let cmd = if delete {
                    ThreadCommand::DeleteThread {
                        env_id,
                        thread_id,
                        remove_clean_worktree,
                    }
                } else {
                    ThreadCommand::ArchiveThread {
                        env_id,
                        thread_id,
                        remove_clean_worktree,
                    }
                };
                match client.request(HubRequest::ThreadCommand(cmd))? {
                    HubResponse::Error(err) => self.set_toast(err),
                    _ => self.set_toast(if delete {
                        "Deleted thread"
                    } else {
                        "Archived thread"
                    }),
                }
            }
            ModalResult::Palette(action) => self.apply_palette_action(action, client)?,
        }
        Ok(())
    }

    fn apply_palette_action(
        &mut self,
        action: PaletteAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match action {
            PaletteAction::NewThread => {
                self.handle_slash_command(Command::New, String::new(), client)
            }
            PaletteAction::SwitchThread => self.open_thread_picker(client),
            PaletteAction::SelectModel => self.open_model_picker(client),
            PaletteAction::SelectSkill => {
                self.handle_slash_command(Command::Skills, String::new(), client)
            }
            PaletteAction::SwitchProject => self.open_project_picker(client),
            PaletteAction::RegisterCwd => {
                self.handle_slash_command(Command::AddProject, String::new(), client)
            }
            PaletteAction::OpenShell => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(
                        ThreadCommand::OpenCompanionShell {
                            env_id: self.env_id.clone(),
                            thread_id: tid,
                        },
                    ))?;
                }
                Ok(())
            }
            PaletteAction::OpenActivitySplit => self.open_activity_split(client),
            PaletteAction::RenameThread => {
                if let Some(snap) = &self.snapshot {
                    self.modal = Some(Modal::RenameThread(RenameThreadModal::new(
                        snap.meta.env_id.clone(),
                        snap.meta.thread_id.clone(),
                        &snap.meta.title,
                    )));
                }
                Ok(())
            }
            PaletteAction::ArchiveDeleteThread => {
                if let Some(snap) = &self.snapshot {
                    match client.request(HubRequest::CheckShellJobs {
                        env_id: snap.meta.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                    }) {
                        Ok(HubResponse::ShellJobs(jobs)) => {
                            self.modal = Some(Modal::ArchiveDelete(ArchiveDeleteModal::new(
                                snap.meta.env_id.clone(),
                                snap.meta.thread_id.clone(),
                                snap.meta.title.clone(),
                                jobs,
                            )));
                        }
                        Ok(HubResponse::Error(err)) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                        Ok(_) => {
                            self.set_toast("Unexpected Hub response while inspecting shell jobs.");
                        }
                        Err(err) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                    }
                }
                Ok(())
            }
            PaletteAction::CopyLastReply => {
                self.copy_last_assistant_reply();
                Ok(())
            }
            PaletteAction::NextBlocked => {
                let resp = client.request(HubRequest::SidebarAction(
                    crate::protocol::SidebarAction::NextBlocked {
                        current_thread_id: self.thread_id.clone(),
                    },
                ))?;
                if let HubResponse::NextBlockedResult {
                    env_id, thread_id, ..
                } = resp
                {
                    self.switch_thread(env_id, Some(thread_id), self.project_id.clone(), client)?;
                } else {
                    self.set_toast("No blocked threads");
                }
                Ok(())
            }
            PaletteAction::ToggleMouse => {
                self.mouse_enabled = !self.mouse_enabled;
                self.set_toast(if self.mouse_enabled {
                    "Mouse capture enabled"
                } else {
                    "Mouse capture disabled"
                });
                Ok(())
            }
            PaletteAction::RefreshTranscript => {
                self.handle_slash_command(Command::Refresh, String::new(), client)
            }
            PaletteAction::InterruptTurn => {
                self.handle_composer_action(ComposerAction::InterruptTurn, client)
            }
            PaletteAction::ReopenRequests => {
                self.reopen_pending_request();
                Ok(())
            }
            PaletteAction::ResumeQueue => {
                self.handle_composer_action(ComposerAction::ResumeQueue, client)
            }
            PaletteAction::ShowHelp => {
                self.modal = Some(Modal::Help(HelpModal));
                Ok(())
            }
            PaletteAction::Quit => {
                self.should_quit = true;
                Ok(())
            }
        }
    }

    fn create_thread_and_send(
        &mut self,
        prompt: String,
        options: NewThreadOptions,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(project_id) = self
            .project_id
            .clone()
            .or_else(|| self.projects.first().map(|p| p.id.clone()))
        else {
            self.composer.restore_last_draft(&prompt);
            self.set_toast("No project selected. Use /project first.");
            return Ok(());
        };
        let project_root = self
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.workspace_root.clone())
            .unwrap_or_else(|| self.project_root.clone());

        let spec = CreateThreadSpec {
            env_id: self.env_id.clone(),
            project_id: project_id.clone(),
            project_root,
            workspace: options.workspace,
            model: options.model,
            runtime_mode: options.runtime_mode,
            interaction_mode: options.interaction_mode,
            prompt: prompt.clone(),
        };
        match client.request(HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec))) {
            Ok(HubResponse::CreatedThread { env_id, thread_id }) => {
                self.composer.exit_new_thread_mode();
                self.switch_thread(env_id, Some(thread_id), Some(project_id), client)?;
            }
            Ok(HubResponse::Error(err)) => {
                self.composer.restore_last_draft(&prompt);
                self.set_toast(format!("Create thread failed (draft preserved): {err}"));
            }
            Err(err) => {
                self.composer.restore_last_draft(&prompt);
                self.set_toast(format!("Hub disconnected (draft preserved): {err}"));
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch_request_response(
        &mut self,
        request_id: &str,
        response: Response,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(tid) = self.thread_id.clone() else {
            return Ok(());
        };
        let resp = match client.request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: self.env_id.clone(),
            thread_id: tid.clone(),
            request_id: request_id.to_owned(),
            response: response.clone().into(),
        })) {
            Ok(resp) => resp,
            Err(err) => {
                // ADR-0003: preserve the entered response when the IPC reply is lost after submit.
                self.saved_pending_response = Some((request_id.to_owned(), response));
                if let Some(req) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                    .cloned()
                {
                    self.request_card = Some(PendingRequestCard::retry(&req, err));
                    self.focus = PaneFocus::RequestCard;
                } else {
                    self.set_toast(err);
                }
                return Ok(());
            }
        };
        match resp {
            HubResponse::RequestOutcome(outcome) => match outcome {
                RequestDispatchResult::Accepted => {
                    self.saved_pending_response = None;
                    self.request_card = None;
                    if let Some(snap) = &mut self.snapshot {
                        snap.pending_requests.retain(|r| r.id() != request_id);
                    }
                    self.focus = PaneFocus::Composer;
                    self.set_toast("Response sent");
                }
                RequestDispatchResult::AlreadyResolved => {
                    self.saved_pending_response = None;
                    self.request_card = None;
                    if let Some(snap) = &mut self.snapshot {
                        snap.pending_requests.retain(|r| r.id() != request_id);
                    }
                    self.focus = PaneFocus::Composer;
                    self.set_toast("Request was already resolved elsewhere");
                }
                RequestDispatchResult::CheckFailed { reason }
                | RequestDispatchResult::Rejected { reason }
                | RequestDispatchResult::Unconfirmed { reason } => {
                    self.saved_pending_response = Some((request_id.to_owned(), response));
                    if let Some(req) = self
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                        .cloned()
                    {
                        self.request_card = Some(PendingRequestCard::retry(&req, reason));
                        self.focus = PaneFocus::RequestCard;
                    } else {
                        self.request_card = None;
                        self.focus = PaneFocus::Composer;
                        self.set_toast(reason);
                    }
                }
            },
            HubResponse::Error(err) => {
                self.set_toast(err);
                self.request_card = None;
                self.focus = PaneFocus::Composer;
            }
            _ => {
                self.request_card = None;
                self.focus = PaneFocus::Composer;
            }
        }
        Ok(())
    }

    fn reopen_pending_request(&mut self) {
        let Some(snap) = &self.snapshot else {
            self.set_toast("No pending requests");
            return;
        };
        if let Some(req) = self
            .pending_requests
            .current(&snap.meta.thread_id, &snap.pending_requests)
            .or_else(|| snap.pending_requests.first())
            .cloned()
        {
            if let Some((saved_id, _)) = &self.saved_pending_response
                && saved_id == req.id()
            {
                self.request_card = Some(PendingRequestCard::retry(
                    &req,
                    "Previous response was unconfirmed. Retry after fresh check?".into(),
                ));
            } else {
                self.request_card = Some(PendingRequestCard::from_request(&req));
            }
            self.focus = PaneFocus::RequestCard;
        } else {
            self.set_toast("No pending requests");
        }
    }

    fn open_worktree_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        let pid = self
            .project_id
            .clone()
            .or_else(|| self.projects.first().map(|p| p.id.clone()));
        if let Some(project_id) = pid
            && let Ok(HubResponse::Branches(branches)) = client.request(HubRequest::ListBranches {
                env_id: self.env_id.clone(),
                project_id,
            })
        {
            self.branches = branches;
        }
        self.modal = Some(Modal::WorktreePicker(WorktreePickerModal::new(
            self.branches.clone(),
            &self.composer.new_options.workspace,
        )));
        Ok(())
    }

    fn open_model_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if self.models.is_empty()
            && let Ok(HubResponse::Models(models)) = client.request(HubRequest::ListModels {
                env_id: self.env_id.clone(),
            })
        {
            self.models = models;
        }
        let current = if self.composer.new_thread_mode {
            self.composer.new_options.model.as_ref()
        } else {
            self.snapshot.as_ref().and_then(|s| s.meta.model.as_ref())
        };
        self.modal = Some(Modal::ModelPicker(ModelPickerModal::new(
            self.models.clone(),
            current,
        )));
        Ok(())
    }

    fn open_project_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if let Ok(HubResponse::Projects(projects)) = client.request(HubRequest::ListProjects {
            env_id: self.env_id.clone(),
        }) {
            if self.thread_id.is_none()
                && let Some(pid) = &self.project_id
                && let Some(project) = projects.iter().find(|p| p.id == *pid)
            {
                self.project_root = project.workspace_root.clone();
                self.file_index.set_root(self.project_root.clone());
                self.skill_index
                    .set_context(self.project_root.clone(), None);
            }
            self.projects = projects;
        }
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.project_root.clone());
        self.modal = Some(Modal::ProjectPicker(ProjectPickerModal::new(
            self.projects.clone(),
            self.env_id.clone(),
            cwd,
        )));
        Ok(())
    }

    fn open_thread_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if let Ok(HubResponse::Projects(projects)) = client.request(HubRequest::ListProjects {
            env_id: self.env_id.clone(),
        }) {
            if self.thread_id.is_none()
                && let Some(pid) = &self.project_id
                && let Some(project) = projects.iter().find(|p| p.id == *pid)
            {
                self.project_root = project.workspace_root.clone();
                self.file_index.set_root(self.project_root.clone());
                self.skill_index
                    .set_context(self.project_root.clone(), None);
            }
            self.projects = projects;
        }
        let mut items = Vec::new();
        for proj in &self.projects {
            collect_picker_threads(&proj.threads, &proj.title, &mut items);
        }
        self.modal = Some(Modal::ThreadPicker(ThreadPickerModal::new(
            items,
            self.thread_id.as_deref(),
        )));
        Ok(())
    }

    fn open_activity_split(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if let Some(tid) = self.thread_id.clone() {
            let resp = client.request(HubRequest::ThreadCommand(
                ThreadCommand::OpenActivitySplit {
                    env_id: self.env_id.clone(),
                    thread_id: tid,
                },
            ))?;
            if let HubResponse::Error(err) = resp {
                self.set_toast(err);
            }
        }
        Ok(())
    }

    fn default_new_thread_options(&self) -> NewThreadOptions {
        let fallback_model = self.models.first().map(crate::models::default_selection);
        if let Some(snap) = &self.snapshot {
            NewThreadOptions {
                workspace: WorkspaceTarget::CurrentCheckout,
                model: snap.meta.model.clone().or(fallback_model),
                runtime_mode: snap.meta.runtime_mode,
                interaction_mode: snap.meta.interaction_mode,
            }
        } else {
            NewThreadOptions {
                model: fallback_model,
                ..NewThreadOptions::default()
            }
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        let max_scroll = self
            .total_wrapped_lines
            .saturating_sub(self.viewport_height);
        self.scroll_from_bottom = (self.scroll_from_bottom + lines).min(max_scroll);
    }

    fn scroll_down(&mut self, lines: usize, client: &mut dyn HubClient) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        if self.scroll_from_bottom == 0 {
            self.has_new_messages = false;
            self.maybe_report_focus_at_bottom(client);
        }
    }

    fn scroll_to_bottom(&mut self, client: &mut dyn HubClient) {
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        self.maybe_report_focus_at_bottom(client);
    }

    fn copy_focused_or_last(&mut self, prefer_code_block: bool) {
        if let Some(idx) = self.focused_item_idx
            && let Some(item) = self.rendered_items_cache.get(idx)
        {
            if prefer_code_block && let Some(code) = item.code_blocks.last().cloned() {
                self.perform_copy(&code, "code block");
                return;
            }
            if !item.copy_text.is_empty() {
                let text = item.copy_text.clone();
                self.perform_copy(&text, "message");
                return;
            }
        }
        if prefer_code_block
            && let Some(code) = self
                .rendered_items_cache
                .iter()
                .rev()
                .find_map(|item| item.code_blocks.last())
                .cloned()
        {
            self.perform_copy(&code, "code block");
            return;
        }
        self.copy_last_assistant_reply();
    }

    fn copy_last_assistant_reply(&mut self) {
        let text = self
            .rendered_items_cache
            .iter()
            .rev()
            .find(|item| item.is_assistant && !item.copy_text.is_empty())
            .map(|item| item.copy_text.clone())
            .or_else(|| {
                self.snapshot.as_ref().and_then(|s| {
                    s.messages
                        .iter()
                        .rev()
                        .find(|m| m.role == "assistant" && !m.text.trim().is_empty())
                        .map(|m| m.text.clone())
                })
            });
        match text {
            Some(body) => self.perform_copy(&body, "assistant reply"),
            None => self.set_toast("Nothing to copy"),
        }
    }

    fn perform_copy(&mut self, text: &str, kind_label: &str) {
        let outcome = if let Some(sink) = &self.osc52_sink {
            let mut writer = SharedWriter(Arc::clone(sink));
            self.clipboard
                .copy_with_fallback(text, &mut writer, self.in_tmux, true)
        } else {
            self.clipboard.copy_to_stdout(text, true)
        };
        match outcome {
            Ok(_) => self.set_toast(format!(
                "Copied {kind_label} ({} chars)",
                text.chars().count()
            )),
            Err(err) => self.set_toast(format!("Copy failed: {err}")),
        }
    }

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
                Paragraph::new(truncate_to_width(toast, toast_area.width as usize))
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
                    .map(|m| format_model_selection(m, &self.models))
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
            } else {
                let model = self
                    .composer
                    .new_options
                    .model
                    .as_ref()
                    .map(|m| format_model_selection(m, &self.models))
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
            row1.push(Span::styled(format!("({b}) "), self.theme.accent()));
        }
        let dir = shorten_path(&self.project_root);
        let row2_text = if usage_label.is_empty() {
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
            let dir = shorten_path(&self.project_root);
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
                    Span::styled(truncate_to_width(command, 72), self.theme.dim()),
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
                    .map(|p| relative_path(p, &self.project_root))
                    .unwrap_or_default();
                let summary = if paths.len() > 1 {
                    format!("{first} (+{} more)", paths.len() - 1)
                } else {
                    first
                };
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled(format!("{verb} "), self.theme.bold()),
                    Span::styled(summary, self.theme.accent()),
                ]);
                let details: Vec<Line<'static>> = paths
                    .iter()
                    .map(|p| {
                        Line::from(vec![
                            Span::styled("    • ", self.theme.border()),
                            Span::styled(relative_path(p, &self.project_root), self.theme.dim()),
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
                    Span::styled(truncate_to_width(query, 72), self.theme.dim()),
                ]);
                (header, Vec::new(), query.clone())
            }
            ActivityEntryKind::Tool { name, summary } => {
                let header = Line::from(vec![
                    Span::styled(format!("  {chevron} "), self.theme.dim()),
                    Span::styled("Tool ", self.theme.bold()),
                    Span::styled(name.clone(), self.theme.dim()),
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
                    Span::styled(title.clone(), self.theme.accent()),
                ]);
                let mut details = Vec::new();
                if let Some(prog) = progress {
                    details.push(Line::from(vec![
                        Span::styled("    │ ", self.theme.border()),
                        Span::styled(prog.clone(), self.theme.dim()),
                    ]));
                }
                if let Some(cid) = child_thread_id {
                    details.push(Line::from(vec![
                        Span::styled("    │ thread: ", self.theme.border()),
                        Span::styled(cid.clone(), self.theme.dim()),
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

fn collect_picker_threads(
    nodes: &[crate::protocol::SidebarThreadNode],
    project_title: &str,
    out: &mut Vec<ThreadPickerItem>,
) {
    for node in nodes {
        out.push(ThreadPickerItem {
            env_id: node.meta.env_id.clone(),
            thread_id: node.meta.thread_id.clone(),
            project_id: node.meta.project_id.clone(),
            project_title: project_title.to_owned(),
            title: node.meta.title.clone(),
            status: node.meta.status.clone(),
            attention: node.attention.state,
            branch: node.meta.branch.clone(),
        });
        collect_picker_threads(&node.children, project_title, out);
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

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Runs the alt-screen ThreadPane event loop against a Hub client.
pub fn run_thread_pane_loop(
    mut client: Box<dyn HubClient>,
    config: Config,
    pane_id: String,
    env_id: String,
    thread_id: Option<String>,
    project_id: Option<String>,
) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut pane = ThreadPane::new(pane_id, env_id, thread_id, project_id, &config);
    if let Err(err) = pane.sync_initial(client.as_mut()) {
        pane.set_toast(err);
    }
    run_pane_with_session(&mut session, &mut pane, client.as_mut())
}

pub(crate) fn run_pane_with_session(
    session: &mut TerminalSession,
    pane: &mut ThreadPane,
    client: &mut dyn HubClient,
) -> Result<(), String> {
    let mut prev_mouse = pane.mouse_enabled;
    loop {
        if pane.should_quit {
            return Ok(());
        }
        if pane.mouse_enabled != prev_mouse {
            let _ = session.set_mouse(pane.mouse_enabled);
            prev_mouse = pane.mouse_enabled;
        }
        session
            .terminal
            .draw(|frame| pane.render(frame, frame.area()))
            .map_err(|e| format!("draw thread pane: {e}"))?;

        loop {
            match client.poll_event(Duration::from_millis(0)) {
                Ok(Some(ev)) => {
                    if let Err(err) = pane.apply_hub_event(ev, client) {
                        pane.set_toast(err);
                    }
                    if pane.should_quit {
                        return Ok(());
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    pane.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    break;
                }
            }
        }

        if event::poll(Duration::from_millis(40)).map_err(|e| format!("poll event: {e}"))? {
            match event::read().map_err(|e| format!("read event: {e}"))? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Err(err) = pane.handle_key(key, client) {
                        pane.set_toast(err);
                    }
                }
                Event::Mouse(mouse) => {
                    if let Err(err) = pane.handle_mouse(mouse, client) {
                        pane.set_toast(err);
                    }
                }
                Event::Paste(text) => {
                    pane.handle_paste(&text);
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else {
            match client.poll_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => {
                    if let Err(err) = pane.apply_hub_event(ev, client) {
                        pane.set_toast(err);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    pane.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }
}
