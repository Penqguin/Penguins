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
use crate::config::Config;
use crate::files::FileIndex;
use crate::keybindings::CompiledShortcuts;
use crate::protocol::{
    AttentionState, BranchInfo, HubClient, HubEvent, HubRequest, HubResponse, ModelCatalogEntry,
    SidebarProjectNode, SidebarSnapshot, ThreadCommand, ThreadSnapshotData,
};
use crate::requests::{PendingRequests, Request, Response};
use crate::skills::SkillIndex;
use crate::state::WorkspaceState;
use crate::theme::Theme;
use crate::tui::TerminalSession;
use crate::tui::composer::{ComposerState, NewThreadOptions};
use crate::tui::modals::{Modal, PendingRequestCard};
use crate::tui::side_chat::SideChatState;
use crate::tui::sidebar::Sidebar;
use crate::tui::tree::TreeModal;
use ratatui::crossterm::event::{self, Event, KeyEventKind, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::text::Line;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod actions;
mod create_delivery;
mod delivery;
mod interaction;
mod overlays;
mod persistence;
mod side_chat_actions;
mod transcript;

const TOAST_TTL: Duration = Duration::from_secs(2);
const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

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

pub struct ThreadPane {
    pub pane_id: String,
    pub env_id: String,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
    pub project_root: String,
    pub snapshot: Option<ThreadSnapshotData>,
    pub models: Vec<ModelCatalogEntry>,
    pub projects: Vec<SidebarProjectNode>,
    pub sidebar_snapshot: SidebarSnapshot,
    pub branches: Vec<BranchInfo>,
    pub composer: ComposerState,
    pub focus: PaneFocus,
    pub scroll_from_bottom: usize,
    pub has_new_messages: bool,
    pub expanded_activity: BTreeSet<String>,
    pub focused_item_idx: Option<usize>,
    pub request_card: Option<PendingRequestCard>,
    pub modal: Option<Modal>,
    pub tree_modal: Option<TreeModal>,
    pub side_chat: SideChatState,
    pub shortcuts: CompiledShortcuts,
    pub narrow_side_chat_cols: u16,
    pub narrow_sidebar_cols: u16,
    pub sidebar_width: u16,
    pub default_side_chat_width: u16,
    pub left_sidebar_overlay: Option<Sidebar>,
    pub state: WorkspaceState,
    pub mouse_enabled: bool,
    pub in_tmux: bool,
    pub tmux_pane_id: Option<String>,
    pub standalone_mode: bool,
    pub workspace_scope: Option<String>,
    pub theme: Theme,
    pub should_quit: bool,

    parent_draft_dirty: bool,
    side_draft_dirty: bool,
    pending_save_flush_at: Option<Instant>,
    side_model_picker_active: bool,
    side_skill_picker_active: bool,
    side_palette_active: bool,
    pending_requests: HashMap<String, PendingRequests>,
    saved_pending_responses: HashMap<(String, String), (String, Response)>,
    pub(super) stale_retry_blocked: HashMap<String, String>,
    file_index: FileIndex,
    skill_index: SkillIndex,
    status_toast: Option<(String, Instant)>,
    last_message_signature: (usize, usize),
    reported_unread_for: Option<(String, String)>,
    reported_side_unread_for: Option<(String, String)>,
    last_focus_notified_at: Option<Instant>,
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
        Self::new_with_state(
            pane_id,
            env_id,
            thread_id,
            project_id,
            config,
            WorkspaceState::load_default(),
        )
    }

    pub fn new_with_state(
        pane_id: String,
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        config: &Config,
        state: WorkspaceState,
    ) -> Self {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default();
        let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
        let tmux_pane_id = std::env::var("TMUX_PANE").ok().filter(|v| !v.is_empty());
        let shortcuts = config.compiled_shortcuts();
        let project_id = project_id.filter(|p| !p.is_empty());
        let mut composer = ComposerState::new();
        composer.shortcuts = shortcuts.labels.clone();
        if let Some(tid) = thread_id.as_deref() {
            let draft_key = WorkspaceState::draft_thread_key(&env_id, tid);
            let saved_draft = state.get_draft(&draft_key).to_owned();
            if !saved_draft.is_empty() {
                composer.load_persisted_draft(&saved_draft);
            }
        } else {
            let mut opts = NewThreadOptions::default();
            if let Some(pid) = project_id.as_deref()
                && let Some(defaults) = state.get_project_defaults(&env_id, pid)
            {
                opts.model = defaults.model.clone();
                opts.branch = defaults.branch.clone();
                opts.workspace = defaults.workspace.clone();
                opts.runtime_mode = defaults.runtime_mode;
                opts.interaction_mode = defaults.interaction_mode;
            }
            let draft_key = WorkspaceState::draft_new_key(&env_id, project_id.as_deref());
            let saved_draft = state.get_draft(&draft_key).to_owned();
            composer.enter_new_thread_mode(opts);
            if !saved_draft.is_empty() {
                composer.load_persisted_draft(&saved_draft);
            }
        }
        let mut side_chat = SideChatState::new(config.side_chat_width);
        side_chat.composer.shortcuts = shortcuts.labels.clone();
        Self {
            pane_id,
            env_id,
            thread_id,
            project_id,
            project_root: cwd.clone(),
            snapshot: None,
            models: Vec::new(),
            projects: Vec::new(),
            sidebar_snapshot: SidebarSnapshot::default(),
            branches: Vec::new(),
            composer,
            focus: PaneFocus::Composer,
            scroll_from_bottom: 0,
            has_new_messages: false,
            expanded_activity: BTreeSet::new(),
            focused_item_idx: None,
            request_card: None,
            modal: None,
            tree_modal: None,
            side_chat,
            shortcuts,
            narrow_side_chat_cols: config.narrow_side_chat_cols,
            narrow_sidebar_cols: config.narrow_sidebar_cols,
            sidebar_width: config.sidebar_width,
            default_side_chat_width: config.side_chat_width.max(30),
            left_sidebar_overlay: None,
            state,
            mouse_enabled: config.mouse,
            in_tmux,
            tmux_pane_id,
            standalone_mode: false,
            workspace_scope: None,
            theme: Theme::detect(),
            should_quit: false,
            parent_draft_dirty: false,
            side_draft_dirty: false,
            pending_save_flush_at: None,
            side_model_picker_active: false,
            side_skill_picker_active: false,
            side_palette_active: false,
            pending_requests: HashMap::new(),
            saved_pending_responses: HashMap::new(),
            stale_retry_blocked: HashMap::new(),
            file_index: FileIndex::new(cwd.clone()),
            skill_index: SkillIndex::new(cwd, None),
            status_toast: None,
            last_message_signature: (0, 0),
            reported_unread_for: None,
            reported_side_unread_for: None,
            last_focus_notified_at: None,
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
        if self.in_tmux
            && let Some(ref tp) = self.tmux_pane_id
        {
            // Bind this pane's window without clobbering `@penguins_last_chat_pane_id` or arming
            // the focus throttle (a slow-booting background pane must never steal focus state).
            let _ = client.request(HubRequest::BindClientWindow {
                window_id: None,
                tmux_pane_id: Some(tp.clone()),
            });
        }
        let resp = client.request(HubRequest::SubscribeThread {
            pane_id: self.pane_id.clone(),
            env_id: self.env_id.clone(),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
        })?;
        if let HubResponse::Thread(Some(snap)) = resp {
            self.reconcile_delivery(&snap.meta.thread_id, client);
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
        self.refresh_sidebar_cache(client);
        if let Some(tid) = self.thread_id.clone() {
            self.side_chat
                .sync_siblings(&self.projects, &self.env_id, Some(&tid));
            let fallback_model = self.models.first().map(crate::models::default_selection);
            self.side_chat.restore_for_parent(
                &self.env_id,
                &tid,
                self.snapshot.as_ref(),
                fallback_model,
                &self.state,
                self.workspace_scope.as_deref(),
                self.default_side_chat_width,
            );
            if self.side_chat.open
                && !self.side_chat.new_mode
                && let Some(sid) = self.side_chat.selected_id.clone()
            {
                let _ = self.subscribe_side_chat(Some(sid), client);
            }
            if let Some(prefs) = self.state.get_thread_prefs(&self.env_id, &tid) {
                self.scroll_from_bottom = prefs.scroll_from_bottom;
            }
        }
        Ok(())
    }

    /// Re-fetches live state for the current parent/side chat without overwriting unsaved UI state.
    pub fn refresh(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if let Some(tid) = self.thread_id.clone() {
            match client.request(HubRequest::SubscribeThread {
                pane_id: self.pane_id.clone(),
                env_id: self.env_id.clone(),
                thread_id: Some(tid),
                project_id: self.project_id.clone(),
            })? {
                HubResponse::Thread(Some(snap)) => {
                    self.reconcile_delivery(&snap.meta.thread_id, client);
                    self.apply_snapshot(snap);
                    self.maybe_report_focus_at_bottom(client);
                }
                HubResponse::Error(err) => self.set_toast(err),
                _ => {}
            }
        }
        self.refresh_sidebar_cache(client);
        if self.side_chat.open
            && !self.side_chat.new_mode
            && let Some(sid) = self.side_chat.selected_id.clone()
        {
            let _ = self.subscribe_side_chat(Some(sid), client);
            self.maybe_report_side_focus_at_bottom(client);
        }
        Ok(())
    }

    pub(super) fn refresh_sidebar_cache(&mut self, client: &mut dyn HubClient) {
        match client.request(HubRequest::GetSidebarSnapshot) {
            Ok(HubResponse::Sidebar(snapshot)) => {
                self.apply_sidebar_snapshot(snapshot);
            }
            Ok(HubResponse::Projects(projects)) => {
                self.apply_projects(projects);
            }
            _ => {
                // Only fall back to ListProjects when no cached snapshot is available.
                if self.projects.is_empty()
                    && let Ok(HubResponse::Projects(projects)) =
                        client.request(HubRequest::ListProjects {
                            env_id: self.env_id.clone(),
                        })
                {
                    self.apply_projects(projects);
                }
            }
        }
    }

    fn apply_sidebar_snapshot(&mut self, snapshot: SidebarSnapshot) {
        let projects = snapshot.projects.clone();
        self.sidebar_snapshot = snapshot.clone();
        self.apply_projects(projects);
        if let Some(overlay) = &mut self.left_sidebar_overlay {
            overlay.apply_snapshot(snapshot);
        }
    }

    fn apply_projects(&mut self, projects: Vec<SidebarProjectNode>) {
        if self.thread_id.is_none()
            && let Some(pid) = &self.project_id
            && let Some(project) = projects
                .iter()
                .find(|p| p.env_id == self.env_id && p.id == *pid)
        {
            self.project_root = project.workspace_root.clone();
            self.file_index.set_root(self.project_root.clone());
            self.skill_index
                .set_context(self.project_root.clone(), None);
            self.composer.new_options.project_label = Some(project.title.clone());
        }
        self.side_chat
            .sync_siblings(&projects, &self.env_id, self.thread_id.as_deref());
        if let Some(sid) = self.side_chat.selected_id.as_deref()
            && let Some(node) = self
                .side_chat
                .siblings
                .iter()
                .find(|n| n.meta.thread_id == sid)
            && node.attention.state != AttentionState::DoneUnread
        {
            self.reported_side_unread_for = None;
        }
        if let Some(tree) = &mut self.tree_modal {
            tree.update_projects(projects.clone());
        }
        if let Some(overlay) = &mut self.left_sidebar_overlay {
            let mut snap = overlay.snapshot.clone();
            snap.projects = projects.clone();
            overlay.apply_snapshot(snap);
        }
        self.sidebar_snapshot.projects = projects.clone();
        self.projects = projects;
    }

    fn matches_snapshot(&self, snap: &ThreadSnapshotData) -> bool {
        self.env_id == snap.meta.env_id && self.thread_id.as_deref() == Some(&snap.meta.thread_id)
    }

    pub fn apply_snapshot(&mut self, snap: ThreadSnapshotData) {
        if !self.matches_snapshot(&snap) {
            return;
        }
        let new_sig = (
            snap.messages.len(),
            snap.messages.last().map_or(0, |m| m.text.len()),
        );
        if self.scroll_from_bottom > 0
            && self.snapshot.is_some()
            && new_sig != self.last_message_signature
        {
            self.has_new_messages = true;
        }
        self.last_message_signature = new_sig;

        self.project_id = Some(snap.meta.project_id.clone());
        if !snap.project_root.is_empty() {
            self.project_root = snap.project_root.clone();
            self.file_index.set_root(self.project_root.clone());
        }
        self.skill_index.set_context(
            self.project_root.clone(),
            snap.meta.model.as_ref().map(|m| m.instance_id.clone()),
        );

        if snap.attention.state != AttentionState::DoneUnread {
            self.reported_unread_for = None;
        }

        // Sync deferred request IDs from Hub attention metadata.
        let pending = self
            .pending_requests
            .entry(self.env_id.clone())
            .or_default();
        for deferred_id in &snap.attention.deferred_request_ids {
            pending.defer(&snap.meta.thread_id, deferred_id);
        }

        // Sync inline pending request card.
        if let Some(card) = &self.request_card {
            // The transcript snapshot can omit request details. Only a response outcome
            // confirms resolution for the purposes of dropping a saved response.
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
            && let Some(req) = pending.automatic(&snap.meta.thread_id, &snap.pending_requests)
        {
            self.request_card = Some(self.pending_card(req));
            // Incoming events never steal focus while Side chat or an overlay is focused.
            if !(self.side_chat.open && self.side_chat.focused)
                && self.modal.is_none()
                && self.tree_modal.is_none()
                && self.left_sidebar_overlay.is_none()
            {
                self.focus = PaneFocus::RequestCard;
            }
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
        // Persist outgoing dirty draft, scroll position, and Side chat preferences before switching.
        self.flush_workspace_state()?;
        self.state.reload_preserving_dirty()?;
        let same_env = self.env_id == env_id;
        let project_id = project_id.filter(|p| !p.is_empty());
        let keep_project = same_env && (thread_id.is_none() || self.thread_id == thread_id);
        let next_project_id = project_id.clone().or_else(|| {
            if keep_project {
                self.project_id.clone()
            } else {
                None
            }
        });
        let subscription = client.request(HubRequest::SubscribeThread {
            pane_id: self.pane_id.clone(),
            env_id: env_id.clone(),
            thread_id: thread_id.clone(),
            project_id: next_project_id.clone(),
        })?;
        if let HubResponse::Error(err) = subscription {
            return Err(err);
        }
        if !same_env {
            self.models = match client.request(HubRequest::ListModels {
                env_id: env_id.clone(),
            }) {
                Ok(HubResponse::Models(models)) => models,
                _ => Vec::new(),
            };
        }
        let new_options = thread_id
            .is_none()
            .then(|| self.default_new_thread_options_for(&env_id, next_project_id.as_deref()));

        let target = (env_id, thread_id);
        let draft = if target.1.is_none() {
            self.state
                .get_draft(&WorkspaceState::draft_new_key(
                    &target.0,
                    next_project_id.as_deref(),
                ))
                .to_owned()
        } else {
            target
                .1
                .as_deref()
                .map(|tid| {
                    self.state
                        .get_draft(&WorkspaceState::draft_thread_key(&target.0, tid))
                })
                .unwrap_or("")
                .to_owned()
        };
        self.composer.reset_for_target(&draft);
        self.parent_draft_dirty = false;
        self.side_draft_dirty = false;

        let previous_root = (same_env && target.1.is_none() && self.project_id == next_project_id)
            .then(|| self.project_root.clone());
        (self.env_id, self.thread_id) = target;
        self.project_id = next_project_id;
        self.snapshot = None;
        self.request_card = None;
        self.modal = None;
        self.left_sidebar_overlay = None;
        self.side_model_picker_active = false;
        self.side_skill_picker_active = false;
        self.side_palette_active = false;
        self.side_chat.focused = false;
        self.side_chat.overlay_dismissed = false;
        self.focus = PaneFocus::Composer;
        self.scroll_from_bottom = self
            .thread_id
            .as_deref()
            .and_then(|tid| self.state.get_thread_prefs(&self.env_id, tid))
            .map_or(0, |p| p.scroll_from_bottom);
        self.has_new_messages = false;
        self.expanded_activity.clear();
        self.focused_item_idx = None;
        self.reported_unread_for = None;
        self.reported_side_unread_for = None;
        self.last_message_signature = (0, 0);
        self.status_toast = None;
        self.transcript_area = Rect::default();
        self.composer_area = Rect::default();
        self.new_messages_badge_area = Rect::default();
        self.item_hitboxes.clear();
        self.rendered_items_cache.clear();
        self.total_wrapped_lines = 0;
        self.viewport_height = 1;
        self.branches.clear();

        self.project_root = self
            .projects
            .iter()
            .find(|project| {
                project.env_id == self.env_id && Some(&project.id) == self.project_id.as_ref()
            })
            .map(|project| project.workspace_root.clone())
            .or(previous_root)
            .unwrap_or_default();
        self.file_index = FileIndex::new(self.project_root.clone());
        self.skill_index = SkillIndex::new(self.project_root.clone(), None);

        if let Some(options) = new_options {
            self.composer.enter_new_thread_mode(options);
            self.notify_if_new_chat_blocked();
        } else {
            self.composer.exit_new_thread_mode();
        }

        match subscription {
            HubResponse::Thread(Some(snap)) => {
                self.reconcile_delivery(&snap.meta.thread_id, client);
                self.apply_snapshot(snap);
                self.maybe_report_focus_at_bottom(client);
            }
            HubResponse::Thread(None)
                if self.thread_id.is_none()
                    && self.project_id.is_some()
                    && self.project_root.is_empty() =>
            {
                self.refresh_sidebar_cache(client);
            }
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
        if let Some(tid) = self.thread_id.clone() {
            self.refresh_sidebar_cache(client);
            self.side_chat
                .sync_siblings(&self.projects, &self.env_id, Some(&tid));
            let fallback_model = self.models.first().map(crate::models::default_selection);
            self.side_chat.restore_for_parent(
                &self.env_id,
                &tid,
                self.snapshot.as_ref(),
                fallback_model,
                &self.state,
                self.workspace_scope.as_deref(),
                self.default_side_chat_width,
            );
            if self.side_chat.open
                && !self.side_chat.new_mode
                && let Some(sid) = self.side_chat.selected_id.clone()
            {
                let _ = self.subscribe_side_chat(Some(sid), client);
            } else {
                let _ = self.subscribe_side_chat(None, client);
            }
        } else {
            self.side_chat.open = false;
            self.side_chat.focused = false;
            self.side_chat.siblings.clear();
            self.side_chat.snapshot = None;
            self.side_chat.request_card = None;
            let _ = self.subscribe_side_chat(None, client);
        }
        self.save_workspace_state();
        Ok(())
    }

    fn saved_response(&self, request_id: &str) -> Option<&Response> {
        let target = (self.env_id.clone(), self.thread_id.clone()?);
        self.saved_pending_responses
            .get(&target)
            .filter(|(saved_id, _)| saved_id == request_id)
            .map(|(_, response)| response)
    }

    fn pending_card(&self, request: &Request) -> PendingRequestCard {
        if self.saved_response(request.id()).is_some() {
            PendingRequestCard::retry(
                request,
                "Previous response was unconfirmed. Retry after fresh check?".into(),
            )
        } else {
            PendingRequestCard::from_request(request)
        }
    }

    pub fn apply_hub_event(
        &mut self,
        event: HubEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match event {
            HubEvent::ThreadUpdated(snap) => {
                // Incoming events never take keyboard focus.
                if self.matches_snapshot(&snap) {
                    self.apply_snapshot(snap);
                    self.maybe_report_focus_at_bottom(client);
                } else if self.env_id == snap.meta.env_id
                    && (self.side_chat.selected_id.as_deref() == Some(snap.meta.thread_id.as_str())
                        || (snap.meta.is_side_chat()
                            && snap.meta.effective_parent_id() == self.thread_id.as_deref()))
                {
                    if snap.attention.state != AttentionState::DoneUnread
                        && self.reported_side_unread_for.as_ref()
                            == Some(&(snap.meta.env_id.clone(), snap.meta.thread_id.clone()))
                    {
                        self.reported_side_unread_for = None;
                    }
                    self.side_chat.apply_snapshot(snap);
                    self.sync_side_request_card();
                    self.maybe_report_side_focus_at_bottom(client);
                }
            }
            HubEvent::SwitchPaneTarget {
                env_id,
                thread_id,
                project_id,
                side_chat_id,
                open_new_side_chat,
            } => {
                if open_new_side_chat && let Some(parent_id) = thread_id {
                    if self.env_id == env_id && self.thread_id.as_deref() == Some(&parent_id) {
                        if !(self.side_chat.open && self.side_chat.new_mode) {
                            self.open_new_side_chat(client)?;
                        }
                    } else {
                        self.switch_thread(env_id, Some(parent_id), project_id, client)?;
                        self.open_new_side_chat(client)?;
                    }
                } else if let (Some(parent_id), Some(sid)) = (thread_id.clone(), side_chat_id) {
                    if !(self.env_id == env_id
                        && self.thread_id.as_deref() == Some(&parent_id)
                        && self.side_chat.open
                        && !self.side_chat.new_mode
                        && self.side_chat.selected_id.as_deref() == Some(&sid))
                    {
                        self.open_parent_with_side_chat(env_id, parent_id, sid, client)?;
                    }
                } else {
                    self.switch_thread(env_id, thread_id, project_id, client)?;
                }
            }
            HubEvent::OpenTreeOverlay => {
                self.open_tree(client)?;
            }
            HubEvent::OpenThreadsOverlay => {
                self.open_thread_picker(client)?;
            }
            HubEvent::ToggleSideChat => {
                self.toggle_side_chat(client)?;
            }
            HubEvent::NewSideChat => {
                self.open_new_side_chat(client)?;
            }
            HubEvent::SidebarUpdated(sidebar) => {
                self.apply_sidebar_snapshot(sidebar);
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
        if self.scroll_from_bottom != 0
            || self.modal.is_some()
            || self.tree_modal.is_some()
            || self.left_sidebar_overlay.is_some()
        {
            return;
        }
        let Some(snap) = &self.snapshot else {
            return;
        };
        if !self.matches_snapshot(snap) || snap.attention.state != AttentionState::DoneUnread {
            return;
        }
        let key = (snap.meta.env_id.clone(), snap.meta.thread_id.clone());
        if self.reported_unread_for.as_ref() == Some(&key) {
            return;
        }
        let res = client.request(HubRequest::ThreadCommand(
            ThreadCommand::ReportFocusAtBottom {
                env_id: snap.meta.env_id.clone(),
                thread_id: snap.meta.thread_id.clone(),
            },
        ));
        if matches!(res, Ok(HubResponse::Ok)) {
            self.reported_unread_for = Some(key);
        }
    }

    pub fn maybe_report_side_focus_at_bottom(&mut self, client: &mut dyn HubClient) {
        if !self.side_chat.open
            || !self.side_chat.focused
            || self.side_chat.scroll_from_bottom != 0
            || self.modal.is_some()
            || self.tree_modal.is_some()
            || self.left_sidebar_overlay.is_some()
        {
            return;
        }
        let Some(sid) = self.side_chat.selected_id.clone() else {
            return;
        };
        let Some(snap) = &self.side_chat.snapshot else {
            return;
        };
        if snap.meta.thread_id != sid {
            return;
        }
        if snap.attention.state != AttentionState::DoneUnread
            && !self.side_chat.unread_ids.contains(&sid)
        {
            return;
        }
        let key = (snap.meta.env_id.clone(), sid.clone());
        if self.reported_side_unread_for.as_ref() == Some(&key) {
            return;
        }
        let res = client.request(HubRequest::ThreadCommand(
            ThreadCommand::ReportFocusAtBottom {
                env_id: snap.meta.env_id.clone(),
                thread_id: sid.clone(),
            },
        ));
        if matches!(res, Ok(HubResponse::Ok)) {
            self.side_chat.unread_ids.remove(&sid);
            self.reported_side_unread_for = Some(key);
        }
    }
}

/// Runs the alt-screen ThreadPane event loop against a Hub client.
pub fn run_thread_pane_loop(
    client: Box<dyn HubClient>,
    config: Config,
    pane_id: String,
    env_id: String,
    thread_id: Option<String>,
    project_id: Option<String>,
) -> Result<(), String> {
    run_thread_pane_loop_scoped(client, config, pane_id, env_id, thread_id, project_id, None)
}

/// Runs the alt-screen ThreadPane event loop scoped to `workspace_scope` for `--resume` persistence.
pub fn run_thread_pane_loop_scoped(
    mut client: Box<dyn HubClient>,
    config: Config,
    pane_id: String,
    env_id: String,
    thread_id: Option<String>,
    project_id: Option<String>,
    workspace_scope: Option<String>,
) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut pane = ThreadPane::new(pane_id, env_id, thread_id, project_id, &config);
    pane.workspace_scope = workspace_scope;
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
            if let Err(err) = pane.flush_workspace_state() {
                pane.should_quit = false;
                pane.set_toast(format!("Save failed (draft kept): {err}"));
            } else {
                return Ok(());
            }
        }
        pane.flush_debounced_save_if_due();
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
                    let is_shutdown = matches!(ev, HubEvent::Shutdown);
                    if let Err(err) = pane.apply_hub_event(ev, client) {
                        pane.set_toast(err);
                    }
                    if pane.should_quit {
                        if let Err(err) = pane.flush_workspace_state() {
                            if is_shutdown {
                                return Err(format!("Failed to save state on shutdown: {err}"));
                            }
                            pane.should_quit = false;
                            pane.set_toast(format!("Save failed (draft kept): {err}"));
                        } else {
                            return Ok(());
                        }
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
                    pane.notify_tmux_focus(client, false);
                    if let Err(err) = pane.handle_key(key, client) {
                        pane.set_toast(err);
                    }
                }
                Event::Mouse(mouse) => {
                    if matches!(mouse.kind, MouseEventKind::Down(_)) {
                        pane.notify_tmux_focus(client, false);
                    }
                    if let Err(err) = pane.handle_mouse(mouse, client) {
                        pane.set_toast(err);
                    }
                }
                Event::FocusGained => {
                    pane.notify_tmux_focus(client, true);
                    pane.maybe_report_focus_at_bottom(client);
                    pane.maybe_report_side_focus_at_bottom(client);
                }
                Event::Paste(text) => {
                    pane.notify_tmux_focus(client, false);
                    pane.handle_paste(&text);
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else {
            match client.poll_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => {
                    let is_shutdown = matches!(ev, HubEvent::Shutdown);
                    if let Err(err) = pane.apply_hub_event(ev, client) {
                        pane.set_toast(err);
                    }
                    if is_shutdown && pane.should_quit {
                        if let Err(err) = pane.flush_workspace_state() {
                            return Err(format!("Failed to save state on shutdown: {err}"));
                        }
                        return Ok(());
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
