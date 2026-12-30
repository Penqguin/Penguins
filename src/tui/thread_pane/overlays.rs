//! Narrow left Sidebar overlay and full-screen `/tree` overlay handlers for [`ThreadPane`].

use super::ThreadPane;
use crate::keybindings::ShortcutAction;
use crate::protocol::{
    HubClient, HubRequest, HubResponse, SidebarToggleMode, ThreadCommand, WorkspaceTarget,
};
use crate::tui::composer::NewThreadOptions;
use crate::tui::modals::{Modal, ThreadPickerItem, ThreadPickerModal};
use crate::tui::sidebar::{Sidebar, SidebarRow};
use crate::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

impl ThreadPane {
    /// Toggles or recovers this window's left Sidebar via Hub, or uses a temporary narrow overlay
    /// when below `narrow_sidebar_cols` (checking tmux window width and live docked sidebar state
    /// in tmux mode) without overwriting persisted visibility/width.
    pub fn toggle_left_sidebar(
        &mut self,
        mode: SidebarToggleMode,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        if self.left_sidebar_overlay.is_some()
            && matches!(mode, SidebarToggleMode::Hide | SidebarToggleMode::Toggle)
        {
            self.left_sidebar_overlay = None;
            return Ok(());
        }
        let use_overlay = if self.in_tmux {
            match client.request(HubRequest::WindowSidebarState {
                window_id: self.tmux_pane_id.clone(),
            }) {
                Ok(HubResponse::WindowSidebarState {
                    has_sidebar,
                    window_width,
                }) => {
                    !has_sidebar
                        && window_width > 0
                        && window_width < self.narrow_sidebar_cols
                        && mode != SidebarToggleMode::Hide
                }
                _ => false,
            }
        } else {
            self.last_area.width > 0 && self.last_area.width < self.narrow_sidebar_cols
        };
        if use_overlay {
            let show = match mode {
                SidebarToggleMode::Show => true,
                SidebarToggleMode::Hide => false,
                SidebarToggleMode::Toggle => self.left_sidebar_overlay.is_none(),
            };
            if show {
                self.open_left_sidebar_overlay(client)?;
            } else {
                self.left_sidebar_overlay = None;
            }
            return Ok(());
        }
        match client.request(HubRequest::ToggleSidebar {
            window_id: self.tmux_pane_id.clone(),
            mode,
        })? {
            HubResponse::Ok => Ok(()),
            HubResponse::Error(err) => {
                self.set_toast(err);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn open_left_sidebar_overlay(
        &mut self,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.refresh_sidebar_cache(client);
        let cfg = crate::config::Config {
            shortcuts: self.shortcuts.labels.clone(),
            mouse: self.mouse_enabled,
            sidebar_width: self.sidebar_width,
            narrow_sidebar_cols: self.narrow_sidebar_cols,
            narrow_side_chat_cols: self.narrow_side_chat_cols,
            side_chat_width: self.default_side_chat_width,
            ..crate::config::Config::default()
        };
        let mut sidebar = Sidebar::new(&cfg);
        let mut snapshot = self.sidebar_snapshot.clone();
        if snapshot.projects.is_empty() && !self.projects.is_empty() {
            snapshot.projects = self.projects.clone();
        }
        snapshot.focused_thread_id = self.thread_id.clone();
        sidebar.apply_snapshot(snapshot);
        if let Some(tid) = &self.thread_id {
            sidebar.select_thread_if_visible(tid);
        }
        self.left_sidebar_overlay = Some(sidebar);
        Ok(())
    }

    pub(super) fn handle_left_sidebar_overlay_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(overlay) = self.left_sidebar_overlay.as_mut() else {
            return Ok(());
        };
        // Forward all keys directly to an active modal or workflow inspector inside the overlay.
        if overlay.modal.is_some() || overlay.inspected_workflow().is_some() {
            let res = overlay.handle_key(key, client);
            if let Some(action) = overlay.take_workflow_action() {
                self.left_sidebar_overlay = None;
                return self.handle_workflow_inspector_action(action, client);
            }
            if overlay.should_quit {
                self.left_sidebar_overlay = None;
            }
            return res;
        }
        if !overlay.filter_active
            && let Some(action) = self.shortcuts.match_action(key)
        {
            match action {
                ShortcutAction::ToggleSidebar | ShortcutAction::FocusRight => {
                    self.left_sidebar_overlay = None;
                    return Ok(());
                }
                ShortcutAction::OpenTree => {
                    self.left_sidebar_overlay = None;
                    return self.open_tree(client);
                }
                ShortcutAction::OpenReview => {
                    if let Some(SidebarRow::Thread { env_id, meta, .. }) =
                        overlay.selected_row().cloned()
                    {
                        self.left_sidebar_overlay = None;
                        return self.open_review_for_thread(
                            env_id,
                            meta.thread_id,
                            None,
                            None,
                            client,
                        );
                    }
                    self.left_sidebar_overlay = None;
                    return self.open_review_entrypoint(None, None, client);
                }
                ShortcutAction::OpenThreads => {
                    self.left_sidebar_overlay = None;
                    return self.open_thread_picker(client);
                }
                ShortcutAction::ToggleSideChat => {
                    self.left_sidebar_overlay = None;
                    return self.toggle_side_chat(client);
                }
                ShortcutAction::NewSideChat => {
                    self.left_sidebar_overlay = None;
                    return self.open_new_side_chat(client);
                }
                ShortcutAction::FocusLeft => return Ok(()),
            }
        }
        let has_mod = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if key.code == KeyCode::Esc
            && !has_mod
            && !overlay.filter_active
            && overlay.filter_query.is_empty()
        {
            self.left_sidebar_overlay = None;
            return Ok(());
        }
        if key.code == KeyCode::Char('q') && !has_mod && !overlay.filter_active {
            self.left_sidebar_overlay = None;
            return Ok(());
        }
        if key.code == KeyCode::Enter
            && !has_mod
            && !overlay.filter_active
            && let Some(row @ SidebarRow::Thread { .. }) = overlay.selected_row().cloned()
        {
            return self.open_overlay_thread_row(row, client);
        }
        if key.code == KeyCode::Char('d')
            && !has_mod
            && !overlay.filter_active
            && let Some(SidebarRow::Thread { env_id, meta, .. }) = overlay.selected_row().cloned()
        {
            self.left_sidebar_overlay = None;
            return self.open_review_for_thread(env_id, meta.thread_id, None, None, client);
        }
        if key.code == KeyCode::Char('n') && !has_mod && !overlay.filter_active {
            let (env_id, pid) = if let Some((e, p)) = overlay.selected_env_and_project() {
                (e, Some(p))
            } else {
                (self.env_id.clone(), self.project_id.clone())
            };
            self.left_sidebar_overlay = None;
            return self.switch_thread(env_id, None, pid, client);
        }
        // Resolve capabilities only when opening a local workflow inspector.
        // Remote inspection and ordinary sidebar browsing require no CLI work.
        if key.code == KeyCode::Enter
            && !has_mod
            && !overlay.filter_active
            && matches!(overlay.selected_row(), Some(SidebarRow::Workflow(wf)) if wf.env_id == "local")
        {
            let caps = self.local_cli_jobs.resolve_capabilities(
                "local",
                client,
                std::time::Instant::now(),
            );
            overlay.apply_local_workflow_caps(&caps);
        }
        let res = overlay.handle_key(key, client);
        if overlay.should_quit {
            self.left_sidebar_overlay = None;
        }
        res
    }

    pub(super) fn open_overlay_thread_row(
        &mut self,
        row: SidebarRow,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let SidebarRow::Thread { env_id, meta, .. } = row else {
            return Ok(());
        };
        self.left_sidebar_overlay = None;
        if meta.is_side_chat()
            && let Some(parent_id) = meta.effective_parent_id()
        {
            return self.open_parent_with_side_chat(
                env_id,
                parent_id.to_owned(),
                meta.thread_id,
                client,
            );
        }
        self.switch_thread(env_id, Some(meta.thread_id), None, client)
    }

    /// Opens the full-screen searchable `/tree` hierarchy overlay.
    pub fn open_tree(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        self.open_tree_with_filter("", client)
    }

    /// Opens `/tree` pre-seeded with a `SearchQuery` filter for cross-project inspection.
    pub fn open_tree_with_filter(
        &mut self,
        initial_filter: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.refresh_sidebar_cache(client);
        self.tree_modal = Some(TreeModal::with_filter(
            self.projects.clone(),
            self.thread_id.as_deref(),
            initial_filter,
        ));
        Ok(())
    }

    pub(super) fn handle_tree_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(tree) = self.tree_modal.as_mut() else {
            return Ok(());
        };
        match tree.handle_key(key) {
            TreeOutcome::Continue => Ok(()),
            TreeOutcome::Close => {
                self.tree_modal = None;
                Ok(())
            }
            TreeOutcome::Open(selection) => {
                self.tree_modal = None;
                match selection {
                    TreeSelection::Thread { env_id, thread_id } => {
                        self.switch_thread(env_id, Some(thread_id), None, client)
                    }
                    TreeSelection::SideChat {
                        env_id,
                        parent_thread_id,
                        side_chat_id,
                    } => self.open_parent_with_side_chat(
                        env_id,
                        parent_thread_id,
                        side_chat_id,
                        client,
                    ),
                }
            }
        }
    }

    pub(super) fn open_thread_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        self.refresh_sidebar_cache(client);
        let mut items = Vec::new();
        for proj in &self.projects {
            collect_picker_threads(&proj.threads, &proj.title, &mut items);
        }
        self.record_thread_picker_numbers(&items);
        self.modal = Some(Modal::ThreadPicker(ThreadPickerModal::new(
            items,
            self.thread_id.as_deref(),
        )));
        Ok(())
    }

    pub(super) fn default_new_thread_options_for(
        &self,
        env_id: &str,
        project_id: Option<&str>,
    ) -> NewThreadOptions {
        let fallback_model = self.models.first().map(crate::models::default_selection);
        let project_label = project_id.and_then(|pid| {
            self.projects
                .iter()
                .find(|p| p.env_id == env_id && p.id == pid)
                .map(|p| p.title.clone())
        });
        if let Some(pid) = project_id
            && let Some(defaults) = self.state.get_project_defaults(env_id, pid)
        {
            return NewThreadOptions {
                workspace: defaults.workspace.clone(),
                branch: defaults.branch.clone(),
                project_label,
                is_side_chat: false,
                model: defaults.model.clone().or(fallback_model),
                runtime_mode: defaults.runtime_mode,
                interaction_mode: defaults.interaction_mode,
            };
        }
        if let Some(snap) = &self.snapshot {
            let same_env = snap.meta.env_id == env_id;
            let same_project = same_env && project_id.is_none_or(|pid| snap.meta.project_id == pid);
            NewThreadOptions {
                workspace: WorkspaceTarget::CurrentCheckout,
                branch: same_project.then(|| snap.meta.branch.clone()).flatten(),
                project_label,
                is_side_chat: false,
                model: if same_env {
                    snap.meta.model.clone().or(fallback_model)
                } else {
                    fallback_model
                },
                runtime_mode: snap.meta.runtime_mode,
                interaction_mode: snap.meta.interaction_mode,
            }
        } else {
            NewThreadOptions {
                project_label,
                model: fallback_model,
                ..NewThreadOptions::default()
            }
        }
    }

    pub(super) fn register_project(
        &mut self,
        env_id: String,
        raw_path: Option<String>,
        client: &mut dyn HubClient,
    ) {
        let base_dir = std::env::current_dir().ok().or_else(|| {
            (!self.project_root.is_empty()).then(|| std::path::PathBuf::from(&self.project_root))
        });
        let raw = match raw_path {
            Some(path) => path,
            None => match base_dir.as_ref().and_then(|dir| dir.to_str()) {
                Some(dir) => dir.to_owned(),
                None if base_dir.is_some() => {
                    self.set_toast("Current directory path is not valid UTF-8.");
                    return;
                }
                None => {
                    self.set_toast("Cannot determine current directory to register.");
                    return;
                }
            },
        };
        let resolved = match crate::files::resolve_project_directory(&raw, base_dir.as_deref()) {
            Ok(path) => path,
            Err(err) => {
                self.set_toast(err);
                return;
            }
        };
        match client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: env_id.clone(),
            path: resolved.clone(),
        })) {
            Ok(HubResponse::Ok) => self.refresh_projects_after_add(&env_id, &resolved, client),
            Ok(HubResponse::Error(err)) => {
                self.set_toast(format!("Failed to register project: {err}"));
            }
            Ok(_) => self.set_toast("Failed to register project: unexpected Hub response."),
            Err(err) => self.set_toast(format!("Failed to register project: {err}")),
        }
    }

    fn refresh_projects_after_add(
        &mut self,
        env_id: &str,
        resolved: &str,
        client: &mut dyn HubClient,
    ) {
        let prior_projects = self.projects.clone();
        self.refresh_sidebar_cache(client);
        let mut refresh_error = None;
        if !self.has_registered_project(env_id, resolved) {
            match client.request(HubRequest::ListProjects {
                env_id: env_id.to_owned(),
            }) {
                Ok(HubResponse::Projects(env_projects)) => {
                    match client.request(HubRequest::GetSidebarSnapshot) {
                        Ok(HubResponse::Sidebar(snapshot)) => {
                            self.apply_sidebar_snapshot(snapshot);
                        }
                        _ => {
                            let mut merged: Vec<_> = prior_projects
                                .into_iter()
                                .filter(|p| p.env_id != env_id)
                                .collect();
                            merged.extend(env_projects);
                            self.apply_projects(merged);
                        }
                    }
                }
                Ok(HubResponse::Error(err)) => refresh_error = Some(err),
                Ok(_) => refresh_error = Some("unexpected Hub response".into()),
                Err(err) => refresh_error = Some(err),
            }
        }
        let display = crate::files::shorten_path(resolved);
        if let Some(err) = refresh_error {
            self.set_toast(format!(
                "Registered {display}, but failed to refresh project list: {err}"
            ));
        } else if !self.has_registered_project(env_id, resolved) {
            self.set_toast(format!(
                "Project {display} was not confirmed in the refreshed project list."
            ));
        } else {
            self.set_toast(format!("Registered project {display}"));
        }
    }

    fn has_registered_project(&self, env_id: &str, path: &str) -> bool {
        self.projects.iter().any(|p| {
            p.env_id == env_id && crate::files::paths_refer_to_same_dir(&p.workspace_root, path)
        })
    }
}

fn collect_picker_threads(
    nodes: &[crate::protocol::SidebarThreadNode],
    project_title: &str,
    out: &mut Vec<ThreadPickerItem>,
) {
    for node in nodes {
        let is_side_chat = node.meta.is_side_chat();
        let parent_thread_id = node.meta.effective_parent_id().map(str::to_owned);
        out.push(ThreadPickerItem {
            env_id: node.meta.env_id.clone(),
            thread_id: node.meta.thread_id.clone(),
            project_id: node.meta.project_id.clone(),
            project_title: project_title.to_owned(),
            title: node.meta.title.clone(),
            status: node.meta.status.clone(),
            attention: node.attention.state,
            branch: node.meta.branch.clone(),
            parent_thread_id,
            is_side_chat,
        });
        collect_picker_threads(&node.children, project_title, out);
    }
}

pub(super) fn cycle_reasoning_option(
    selection: &mut crate::protocol::ModelSelection,
    catalog: &[crate::protocol::ModelCatalogEntry],
) -> String {
    let entry = catalog
        .iter()
        .find(|e| e.instance_id == selection.instance_id && e.slug == selection.model);
    let Some(opt) = entry.and_then(|e| {
        e.options
            .iter()
            .find(|o| o.id == "reasoningEffort" || o.id == "reasoning")
    }) else {
        return format!(
            "{} has no configurable reasoning option",
            crate::models::format_model_selection(selection, catalog)
        );
    };
    if opt.values.is_empty() {
        return "No reasoning values available".into();
    }
    let current = selection
        .options
        .get(&opt.id)
        .map(String::as_str)
        .unwrap_or("");
    let idx = opt
        .values
        .iter()
        .position(|v| v == current)
        .map(|i| (i + 1) % opt.values.len())
        .unwrap_or(0);
    let next = opt.values[idx].clone();
    selection.options.insert(opt.id.clone(), next.clone());
    format!("Reasoning: {next}")
}
