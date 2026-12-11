//! Docked Herdr-style Sidebar pane (ADR-0004, ADR-0008).
//!
//! # Interaction Contract
//! - Displays Environments (header hidden when only one is configured), Projects, Threads
//!   with collapsible nested subagent trees, and active Workflows (auto-hidden when empty).
//! - Renders 5-state Attention badges (`Blocked` > `Failed` > `Working` > `Done` > `Idle`),
//!   muted `(def)` indicator for deferred requests, `+N` queue counts, and bubbled `▲`
//!   attention badges on collapsed parent threads.
//! - Keys: `j`/`k` highlight without switching panes; `Space` peeks in-place keeping
//!   Sidebar focus; `Enter` opens and focuses Composer; `v`/`s` side-by-side split;
//!   `w` promotes to dedicated Thread window; `n` new thread; `b` jumps to next blocked
//!   (auto-expanding `expand_ancestors`); `t` opens Companion shell; `/` live fuzzy filter;
//!   `r` rename; `x` checks active shell jobs then opens archive/delete confirmation.

use crate::config::Config;
use crate::protocol::{
    HubClient, HubEvent, HubRequest, HubResponse, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode, ThreadAttention, ThreadMeta, WorkflowSummary,
};
use crate::theme::Theme;
use crate::tui::TerminalSession;
use crate::tui::modals::Modal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::Rect;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

mod interaction;
mod view;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarRow {
    Environment {
        env_id: String,
        label: String,
        connected: bool,
        is_remote: bool,
    },
    Project {
        env_id: String,
        project_id: String,
        title: String,
        collapsed: bool,
    },
    Thread {
        env_id: String,
        project_id: String,
        meta: Box<ThreadMeta>,
        attention: ThreadAttention,
        depth: usize,
        has_children: bool,
        expanded: bool,
        is_focused: bool,
        has_window: bool,
    },
    WorkflowsHeader,
    Workflow(WorkflowSummary),
}

impl SidebarRow {
    pub fn thread_id(&self) -> Option<&str> {
        match self {
            Self::Thread { meta, .. } => Some(&meta.thread_id),
            _ => None,
        }
    }

    pub fn env_id(&self) -> Option<&str> {
        match self {
            Self::Environment { env_id, .. }
            | Self::Project { env_id, .. }
            | Self::Thread { env_id, .. } => Some(env_id),
            Self::Workflow(w) => Some(&w.env_id),
            Self::WorkflowsHeader => None,
        }
    }

    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project { project_id, .. } | Self::Thread { project_id, .. } => Some(project_id),
            _ => None,
        }
    }
}

pub struct Sidebar {
    pub snapshot: SidebarSnapshot,
    pub rows: Vec<SidebarRow>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub collapsed_projects: BTreeSet<String>,
    pub expanded_threads: BTreeSet<String>,
    pub filter_active: bool,
    pub filter_query: String,
    pub modal: Option<Modal>,
    pub mouse_enabled: bool,
    pub theme: Theme,
    pub should_quit: bool,

    status_toast: Option<(String, Instant)>,
    last_click: Option<(usize, Instant)>,
    last_area: Rect,
    list_area: Rect,
    started_at: Instant,
}

impl Sidebar {
    pub fn new(config: &Config) -> Self {
        Self {
            snapshot: SidebarSnapshot::default(),
            rows: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            collapsed_projects: BTreeSet::new(),
            expanded_threads: BTreeSet::new(),
            filter_active: false,
            filter_query: String::new(),
            modal: None,
            mouse_enabled: config.mouse,
            theme: Theme::detect(),
            should_quit: false,
            status_toast: None,
            last_click: None,
            last_area: Rect::default(),
            list_area: Rect::default(),
            started_at: Instant::now(),
        }
    }

    pub fn toast(&self) -> Option<&str> {
        self.status_toast
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(m, _)| m.as_str())
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + Duration::from_secs(2)));
    }

    pub fn sync_initial(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        match client.request(HubRequest::SubscribeSidebar)? {
            HubResponse::Sidebar(snapshot) => self.apply_snapshot(snapshot),
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
        Ok(())
    }

    pub fn apply_snapshot(&mut self, snapshot: SidebarSnapshot) {
        let prev_selected_id = self
            .rows
            .get(self.selected)
            .and_then(SidebarRow::thread_id)
            .map(str::to_owned);
        self.snapshot = snapshot;
        self.rebuild_rows();
        if let Some(tid) = prev_selected_id
            && let Some(pos) = self.rows.iter().position(|r| r.thread_id() == Some(&tid))
        {
            self.selected = pos;
        } else if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    pub fn apply_hub_event(&mut self, event: HubEvent) {
        match event {
            HubEvent::SidebarUpdated(snapshot) => self.apply_snapshot(snapshot),
            HubEvent::Notice(msg) | HubEvent::Error(msg) => self.set_toast(msg),
            HubEvent::Shutdown => self.should_quit = true,
            _ => {}
        }
    }

    pub fn expand_ancestors(&mut self, ancestors: &[String]) {
        for ancestor_id in ancestors {
            self.expanded_threads.insert(ancestor_id.clone());
        }
        self.rebuild_rows();
    }

    pub fn select_thread(&mut self, thread_id: &str) {
        // Ensure parent project is expanded if needed.
        if let Some(proj_id) = find_project_for_thread(&self.snapshot.projects, thread_id) {
            self.collapsed_projects.remove(&proj_id);
        }
        self.rebuild_rows();
        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| r.thread_id() == Some(thread_id))
        {
            self.selected = pos;
        }
    }

    pub fn selected_row(&self) -> Option<&SidebarRow> {
        self.rows.get(self.selected)
    }
}

fn find_project_for_thread(projects: &[SidebarProjectNode], thread_id: &str) -> Option<String> {
    fn contains_thread(nodes: &[SidebarThreadNode], tid: &str) -> bool {
        nodes
            .iter()
            .any(|n| n.meta.thread_id == tid || contains_thread(&n.children, tid))
    }
    projects
        .iter()
        .find(|p| contains_thread(&p.threads, thread_id))
        .map(|p| p.id.clone())
}

/// Runs the alt-screen docked Sidebar event loop against the Hub.
pub fn run_sidebar_loop(mut client: Box<dyn HubClient>, config: Config) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut sidebar = Sidebar::new(&config);
    if let Err(err) = sidebar.sync_initial(client.as_mut()) {
        sidebar.set_toast(err);
    }

    loop {
        if sidebar.should_quit {
            return Ok(());
        }
        session
            .terminal
            .draw(|frame| sidebar.render(frame, frame.area()))
            .map_err(|e| format!("draw sidebar: {e}"))?;

        loop {
            match client.poll_event(Duration::from_millis(0)) {
                Ok(Some(ev)) => {
                    sidebar.apply_hub_event(ev);
                    if sidebar.should_quit {
                        return Ok(());
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    sidebar.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    break;
                }
            }
        }

        if event::poll(Duration::from_millis(50)).map_err(|e| format!("poll event: {e}"))? {
            match event::read().map_err(|e| format!("read event: {e}"))? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Err(err) = sidebar.handle_key(key, client.as_mut()) {
                        sidebar.set_toast(err);
                    }
                }
                Event::Mouse(mouse) => {
                    if let Err(err) = sidebar.handle_mouse(mouse, client.as_mut()) {
                        sidebar.set_toast(err);
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else {
            match client.poll_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => sidebar.apply_hub_event(ev),
                Ok(None) => {}
                Err(err) => {
                    sidebar.set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }
}
