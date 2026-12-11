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
use crate::protocol::{
    AttentionState, BranchInfo, HubClient, HubEvent, HubRequest, HubResponse, ModelCatalogEntry,
    SidebarProjectNode, ThreadCommand, ThreadSnapshotData,
};
use crate::requests::{PendingRequests, Request, Response};
use crate::skills::SkillIndex;
use crate::theme::Theme;
use crate::tui::TerminalSession;
use crate::tui::composer::{ComposerState, NewThreadOptions};
use crate::tui::modals::{Modal, PendingRequestCard};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::text::Line;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod actions;
mod interaction;
mod transcript;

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

    drafts: HashMap<(String, Option<String>), String>,
    pending_requests: HashMap<String, PendingRequests>,
    saved_pending_responses: HashMap<(String, String), (String, Response)>,
    file_index: FileIndex,
    skill_index: SkillIndex,
    status_toast: Option<(String, Instant)>,
    last_message_signature: (usize, usize),
    reported_unread_for: Option<(String, String)>,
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
            pending_requests: HashMap::new(),
            saved_pending_responses: HashMap::new(),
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
            self.apply_projects(projects);
        }
        Ok(())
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
        }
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
        let same_env = self.env_id == env_id;
        let new_options = thread_id.is_none().then(|| {
            let mut options = self.default_new_thread_options();
            if !same_env {
                options.model = None;
            }
            options
        });

        self.drafts.insert(
            (self.env_id.clone(), self.thread_id.clone()),
            self.composer.draft_for_target(),
        );
        let keep_project = same_env && (thread_id.is_none() || self.thread_id == thread_id);
        let target = (env_id, thread_id);
        let draft = self
            .drafts
            .get(&target)
            .map(String::as_str)
            .unwrap_or_default();
        self.composer.reset_for_target(draft);

        let project_id = project_id.or_else(|| {
            if keep_project {
                self.project_id.clone()
            } else {
                None
            }
        });
        let previous_root = (same_env && target.1.is_none() && self.project_id == project_id)
            .then(|| self.project_root.clone());
        (self.env_id, self.thread_id) = target;
        self.project_id = project_id;
        self.snapshot = None;
        self.request_card = None;
        self.modal = None;
        self.focus = PaneFocus::Composer;
        self.scroll_from_bottom = 0;
        self.has_new_messages = false;
        self.expanded_activity.clear();
        self.focused_item_idx = None;
        self.reported_unread_for = None;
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
        if !same_env {
            self.models.clear();
        }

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
        } else {
            self.composer.exit_new_thread_mode();
        }

        match client.request(HubRequest::SubscribeThread {
            pane_id: self.pane_id.clone(),
            env_id: self.env_id.clone(),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
        })? {
            HubResponse::Thread(Some(snap)) => {
                self.apply_snapshot(snap);
                self.maybe_report_focus_at_bottom(client);
            }
            HubResponse::Thread(None)
                if self.thread_id.is_none()
                    && self.project_id.is_some()
                    && self.project_root.is_empty() =>
            {
                match client.request(HubRequest::ListProjects {
                    env_id: self.env_id.clone(),
                }) {
                    Ok(HubResponse::Projects(projects)) => self.apply_projects(projects),
                    Ok(HubResponse::Error(err)) | Err(err) => self.set_toast(err),
                    _ => {}
                }
            }
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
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
                if self.matches_snapshot(&snap) {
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
                self.apply_projects(sidebar.projects);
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
        if !self.matches_snapshot(snap) || snap.attention.state != AttentionState::DoneUnread {
            return;
        }
        let key = (snap.meta.env_id.clone(), snap.meta.thread_id.clone());
        if self.reported_unread_for.as_ref() == Some(&key) {
            return;
        }
        self.reported_unread_for = Some(key);
        let _ = client.request(HubRequest::ThreadCommand(
            ThreadCommand::ReportFocusAtBottom {
                env_id: snap.meta.env_id.clone(),
                thread_id: snap.meta.thread_id.clone(),
            },
        ));
    }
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
