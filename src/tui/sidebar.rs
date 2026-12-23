//! Docked Herdr-style Sidebar pane (ADR-0004, ADR-0008).
//!
//! # Interaction Contract
//! - Per Environment (header hidden when only one is configured), displays three disjoint
//!   sections:
//!   - **Running** (open by default): project dropdowns ONLY for projects with active jobs.
//!   - **Unsettled** (open by default): flat list of remaining open or attention threads with
//!     compact project context.
//!   - **Settled** (collapsed by default): flat list of T3-settled threads without unresolved
//!     attention, with compact project context.
//! - Active Workflows are shown below when non-empty (auto-hidden when empty).
//! - Renders 5-state Attention badges (`Blocked` > `Failed` > `Working` > `Done` > `Idle`),
//!   muted `(def)` indicator for deferred requests, `+N` queue counts, and compact descendant
//!   activity badges (including bubbled `▲`) on collapsed rows.
//! - Keys: `j`/`k` highlight without switching panes; `Space` peeks in-place keeping
//!   Sidebar focus; `Enter` opens and focuses Composer (or toggles section/project, or opens
//!   a read-only snapshot inspector for Workflows);
//!   `h`/`l` or `←`/`→` collapse/expand; `v`/`s` side-by-side split; `w` promotes to dedicated
//!   Thread window; `n` new thread; `b` jumps to next blocked (auto-expanding ancestors);
//!   `t` opens Companion shell; `/` live fuzzy + `is:*` status search across all sections;
//!   `r` rename; `x` checks active shell jobs then opens archive/delete confirmation.

use crate::config::Config;
use crate::keybindings::CompiledShortcuts;
use crate::protocol::{
    HubClient, HubEvent, HubRequest, HubResponse, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode, ThreadAttention, ThreadMeta, WorkflowSummary,
};
use crate::theme::Theme;
use crate::tui::TerminalSession;
use crate::tui::modals::Modal;
pub use crate::tui::thread_search::{DescendantSummary, SidebarSection};
use crate::tui::thread_search::{SearchQuery, classify_root};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::Rect;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

mod interaction;
mod view;
mod workflow;
mod workflow_actions;

pub use workflow::{WorkflowInspector, WorkflowInspectorAction};

/// Sentinel stored in [`Sidebar::selected`] when selection has been explicitly cleared.
pub(super) const NO_SELECTION: usize = usize::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarRow {
    Environment {
        env_id: String,
        label: String,
        connected: bool,
        is_remote: bool,
    },
    Section {
        env_id: String,
        section: SidebarSection,
        count: usize,
        collapsed: bool,
        attention: DescendantSummary,
    },
    Project {
        env_id: String,
        project_id: String,
        title: String,
        count: usize,
        collapsed: bool,
        attention: DescendantSummary,
    },
    Thread {
        env_id: String,
        project_id: String,
        project_title: String,
        section: SidebarSection,
        meta: Box<ThreadMeta>,
        attention: ThreadAttention,
        descendants: DescendantSummary,
        depth: usize,
        has_children: bool,
        expanded: bool,
        is_focused: bool,
        has_window: bool,
    },
    WorkflowsHeader,
    Workflow(WorkflowSummary),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RowIdentity {
    Environment(String),
    Section(String, SidebarSection),
    Project(String, String),
    Thread(String, String),
    WorkflowsHeader,
    Workflow(String, String),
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
            | Self::Section { env_id, .. }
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

    fn identity(&self) -> RowIdentity {
        match self {
            Self::Environment { env_id, .. } => RowIdentity::Environment(env_id.clone()),
            Self::Section {
                env_id, section, ..
            } => RowIdentity::Section(env_id.clone(), *section),
            Self::Project {
                env_id, project_id, ..
            } => RowIdentity::Project(env_id.clone(), project_id.clone()),
            Self::Thread { env_id, meta, .. } => {
                RowIdentity::Thread(env_id.clone(), meta.thread_id.clone())
            }
            Self::WorkflowsHeader => RowIdentity::WorkflowsHeader,
            Self::Workflow(w) => RowIdentity::Workflow(w.env_id.clone(), w.id.clone()),
        }
    }
}

pub struct Sidebar {
    pub snapshot: SidebarSnapshot,
    pub rows: Vec<SidebarRow>,
    pub selected: usize,
    pub scroll_offset: usize,
    /// Collapsed Running project dropdowns keyed by `(env_id, project_id)`.
    pub collapsed_projects: BTreeSet<(String, String)>,
    /// Collapsed sections among those that default open (`Running`, `Unsettled`).
    collapsed_sections: BTreeSet<(String, SidebarSection)>,
    /// Expanded sections among those that default collapsed (`Settled`).
    expanded_sections: BTreeSet<(String, SidebarSection)>,
    pub expanded_threads: BTreeSet<String>,
    pub filter_active: bool,
    pub filter_query: String,
    pub modal: Option<Modal>,
    workflow_inspector: Option<WorkflowInspector>,
    local_workflow_actions_enabled: bool,
    pending_workflow_action: Option<WorkflowInspectorAction>,
    local_cli_jobs: crate::tui::thread_pane::actions::local_cli_jobs::LocalCliJobTracker,
    pub shortcuts: CompiledShortcuts,
    pub mouse_enabled: bool,
    pub theme: Theme,
    pub should_quit: bool,
    pub tmux_pane_id: Option<String>,

    status_toast: Option<(String, Instant)>,
    pre_search_selection: Option<RowIdentity>,
    last_click: Option<(RowIdentity, Instant)>,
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
            collapsed_sections: BTreeSet::new(),
            expanded_sections: BTreeSet::new(),
            expanded_threads: BTreeSet::new(),
            filter_active: false,
            filter_query: String::new(),
            modal: None,
            workflow_inspector: None,
            local_workflow_actions_enabled: false,
            pending_workflow_action: None,
            local_cli_jobs:
                crate::tui::thread_pane::actions::local_cli_jobs::LocalCliJobTracker::default(),
            shortcuts: config.compiled_shortcuts(),
            mouse_enabled: config.mouse,
            theme: Theme::detect(),
            should_quit: false,
            tmux_pane_id: std::env::var("TMUX_PANE").ok().filter(|s| !s.is_empty()),
            status_toast: None,
            pre_search_selection: None,
            last_click: None,
            last_area: Rect::default(),
            list_area: Rect::default(),
            started_at: Instant::now(),
        }
    }

    pub fn is_filtering(&self) -> bool {
        !SearchQuery::parse(&self.filter_query).is_empty()
    }

    pub fn is_section_collapsed(&self, env_id: &str, section: SidebarSection) -> bool {
        match section {
            SidebarSection::Settled => !self
                .expanded_sections
                .contains(&(env_id.to_owned(), section)),
            SidebarSection::Running | SidebarSection::Unsettled => self
                .collapsed_sections
                .contains(&(env_id.to_owned(), section)),
        }
    }

    pub fn set_section_collapsed(
        &mut self,
        env_id: &str,
        section: SidebarSection,
        collapsed: bool,
    ) {
        let key = (env_id.to_owned(), section);
        match section {
            SidebarSection::Settled => {
                if collapsed {
                    self.expanded_sections.remove(&key);
                } else {
                    self.expanded_sections.insert(key);
                }
            }
            SidebarSection::Running | SidebarSection::Unsettled => {
                if collapsed {
                    self.collapsed_sections.insert(key);
                } else {
                    self.collapsed_sections.remove(&key);
                }
            }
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
        let prev_identity = self.rows.get(self.selected).map(SidebarRow::identity);
        let prev_ancestors = prev_identity
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        self.snapshot = snapshot;
        if let Some(inspector) = &mut self.workflow_inspector {
            inspector.sync_snapshot(&self.snapshot);
        }
        self.rebuild_rows();
        let new_ancestors = prev_identity
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        self.restore_selection(&[prev_identity], &[&new_ancestors, &prev_ancestors]);
    }

    /// Returns the active read-only Workflow snapshot inspector, if open.
    pub fn inspected_workflow(&self) -> Option<&WorkflowInspector> {
        self.workflow_inspector.as_ref()
    }

    pub fn set_local_workflow_actions_enabled(&mut self, enabled: bool) {
        self.local_workflow_actions_enabled = enabled;
        if let Some(inspector) = &mut self.workflow_inspector {
            inspector.set_local_actions_enabled(enabled);
        }
    }

    pub fn take_workflow_action(&mut self) -> Option<WorkflowInspectorAction> {
        self.pending_workflow_action.take()
    }

    pub(super) fn clear_filter(&mut self) {
        let prev_identity = self.rows.get(self.selected).map(SidebarRow::identity);
        let prior = self.pre_search_selection.take();
        let prev_ancestors = prev_identity
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        let prior_ancestors = prior
            .as_ref()
            .map(|id| self.ancestor_identities(id))
            .unwrap_or_default();
        self.filter_active = false;
        self.filter_query.clear();
        self.rebuild_rows();
        self.restore_selection(
            &[prev_identity, prior],
            &[&prev_ancestors, &prior_ancestors],
        );
    }

    fn restore_selection(
        &mut self,
        preferred: &[Option<RowIdentity>],
        ancestor_chains: &[&[RowIdentity]],
    ) {
        for ident in preferred.iter().flatten() {
            if let Some(pos) = self.rows.iter().position(|r| r.identity() == *ident) {
                self.selected = pos;
                return;
            }
        }
        for chain in ancestor_chains {
            for ident in *chain {
                if let Some(pos) = self.rows.iter().position(|r| r.identity() == *ident) {
                    self.selected = pos;
                    return;
                }
            }
        }
        // ADR-0014: when a selected Workflow disappears and no Workflows/Environment header
        // remains, clear selection instead of clamping onto an unrelated Thread row.
        if preferred
            .iter()
            .flatten()
            .any(|ident| matches!(ident, RowIdentity::Workflow(_, _)))
        {
            self.selected = NO_SELECTION;
            return;
        }
        if self.selected != NO_SELECTION && self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn ancestor_identities(&self, ident: &RowIdentity) -> Vec<RowIdentity> {
        match ident {
            RowIdentity::Thread(env_id, thread_id) => {
                for proj in &self.snapshot.projects {
                    if &proj.env_id != env_id {
                        continue;
                    }
                    for root in &proj.threads {
                        let mut chain = Vec::new();
                        if find_thread_ancestors(std::slice::from_ref(root), thread_id, &mut chain)
                        {
                            let section = classify_root(root);
                            let mut out: Vec<RowIdentity> = chain
                                .into_iter()
                                .rev()
                                .map(|tid| RowIdentity::Thread(env_id.clone(), tid))
                                .collect();
                            if section == SidebarSection::Running {
                                out.push(RowIdentity::Project(env_id.clone(), proj.id.clone()));
                            }
                            out.push(RowIdentity::Section(env_id.clone(), section));
                            out.push(RowIdentity::Environment(env_id.clone()));
                            return out;
                        }
                    }
                }
                Vec::new()
            }
            RowIdentity::Project(env_id, _) => vec![
                RowIdentity::Section(env_id.clone(), SidebarSection::Running),
                RowIdentity::Environment(env_id.clone()),
            ],
            RowIdentity::Section(env_id, _) => vec![RowIdentity::Environment(env_id.clone())],
            RowIdentity::Workflow(env_id, _) => vec![
                RowIdentity::WorkflowsHeader,
                RowIdentity::Environment(env_id.clone()),
            ],
            RowIdentity::Environment(_) | RowIdentity::WorkflowsHeader => Vec::new(),
        }
    }

    pub fn apply_hub_event(&mut self, event: HubEvent) {
        match event {
            HubEvent::SidebarUpdated(snapshot) => self.apply_snapshot(snapshot),
            HubEvent::LocalCliJobUpdated(update) => self.apply_local_cli_job_update(update),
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

    /// Selects `thread_id`, expanding its containing section and (for Running) project dropdown
    /// if needed so the row becomes visible (skipped while filtering to preserve stored collapse state).
    pub fn select_thread(&mut self, thread_id: &str) {
        if !self.is_filtering()
            && let Some((env_id, proj_id, section)) =
                locate_thread(&self.snapshot.projects, thread_id)
        {
            self.set_section_collapsed(&env_id, section, false);
            if section == SidebarSection::Running {
                self.collapsed_projects.remove(&(env_id, proj_id));
            }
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

    /// Selects `thread_id` only if it is already visible in `self.rows` (preserves default
    /// collapse states such as collapsed `Settled`).
    pub fn select_thread_if_visible(&mut self, thread_id: &str) {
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

    pub fn selected_env_and_project(&self) -> Option<(String, String)> {
        if let Some(row) = self.selected_row() {
            if let (Some(env_id), Some(proj_id)) = (row.env_id(), row.project_id()) {
                return Some((env_id.to_owned(), proj_id.to_owned()));
            }
            if let Some(env_id) = row.env_id()
                && let Some(proj) = self.snapshot.projects.iter().find(|p| p.env_id == env_id)
            {
                return Some((proj.env_id.clone(), proj.id.clone()));
            }
        }
        self.snapshot
            .projects
            .first()
            .map(|p| (p.env_id.clone(), p.id.clone()))
    }
}

fn find_thread_ancestors(
    nodes: &[SidebarThreadNode],
    target_id: &str,
    ancestors: &mut Vec<String>,
) -> bool {
    for node in nodes {
        if node.meta.thread_id == target_id {
            return true;
        }
        ancestors.push(node.meta.thread_id.clone());
        if find_thread_ancestors(&node.children, target_id, ancestors) {
            return true;
        }
        ancestors.pop();
    }
    false
}

fn locate_thread(
    projects: &[SidebarProjectNode],
    thread_id: &str,
) -> Option<(String, String, SidebarSection)> {
    fn contains_thread(nodes: &[SidebarThreadNode], tid: &str) -> bool {
        nodes
            .iter()
            .any(|n| n.meta.thread_id == tid || contains_thread(&n.children, tid))
    }
    for proj in projects {
        for root in &proj.threads {
            if root.meta.thread_id == thread_id || contains_thread(&root.children, thread_id) {
                return Some((proj.env_id.clone(), proj.id.clone(), classify_root(root)));
            }
        }
    }
    None
}

/// Runs the alt-screen docked Sidebar event loop against the Hub.
pub fn run_sidebar_loop(mut client: Box<dyn HubClient>, config: Config) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut sidebar = Sidebar::new(&config);
    if let Err(err) = sidebar.sync_initial(client.as_mut()) {
        sidebar.set_toast(err);
    }
    sidebar.refresh_workflow_capabilities(client.as_mut());
    if let Some(ref tp) = sidebar.tmux_pane_id {
        let _ = client.request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(tp.clone()),
        });
    }

    loop {
        if sidebar.should_quit {
            return Ok(());
        }
        sidebar.poll_local_cli_jobs(client.as_mut());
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
                    if let Some(action) = sidebar.take_workflow_action() {
                        sidebar.open_workflow_action(action, client.as_mut());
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
