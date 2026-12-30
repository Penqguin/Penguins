//! ADR-0009 per-window navigation, Sidebar toggle/recovery, and targeted pane routing helpers.

use super::{ClientWindowBinding, Core, OutboundTarget, SubscriberRole};
use crate::protocol::{HubEvent, HubResponse, SidebarToggleMode};
use crate::state::WorkspaceState;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::posix_quote;
use std::path::{Path, PathBuf};

/// Resolves the window ID (`@N`) associated with a request or requesting subscriber.
pub(super) fn resolve_client_window(
    core: &Core,
    client_id: u64,
    explicit_window_id: Option<&str>,
) -> Option<String> {
    if let Some(win) = explicit_window_id.filter(|w| !w.trim().is_empty()) {
        if let Some(runner) = core.tmux.as_ref() {
            let layout = TmuxLayout::new(runner, core.session.clone());
            if win.starts_with('%') {
                return layout.pane_window_id(win);
            }
            return layout.window_id(Some(win)).or_else(|| Some(win.to_owned()));
        }
        return Some(win.to_owned());
    }
    if let Some(binding) = core.client_windows.get(&client_id) {
        if let Some(tp) = binding.tmux_pane_id.as_deref()
            && let Some(runner) = core.tmux.as_ref()
        {
            let layout = TmuxLayout::new(runner, core.session.clone());
            if let Some(win) = layout.pane_window_id(tp) {
                return Some(win);
            }
        }
        if let Some(win) = binding.window_id.as_deref() {
            return Some(win.to_owned());
        }
    }
    core.tmux.as_ref().and_then(|runner| {
        let layout = TmuxLayout::new(runner, core.session.clone());
        layout.window_id(None)
    })
}

/// Binds a client's tmux pane/window metadata for accurate per-window routing.
pub(super) fn bind_client_window(
    core: &mut Core,
    client_id: u64,
    window_id: Option<String>,
    tmux_pane_id: Option<String>,
) {
    let tmux_pane_id = tmux_pane_id
        .map(|tp| tp.trim().to_owned())
        .filter(|tp| !tp.is_empty());
    let resolved_win = match (tmux_pane_id.as_deref(), core.tmux.as_ref()) {
        (Some(tp), Some(runner)) => {
            let layout = TmuxLayout::new(runner, core.session.clone());
            layout.pane_window_id(tp)
        }
        _ => window_id
            .map(|w| w.trim().to_owned())
            .filter(|w| !w.is_empty()),
    };
    core.client_windows.insert(
        client_id,
        ClientWindowBinding {
            window_id: resolved_win,
            tmux_pane_id,
        },
    );
}

/// Resolves the single chat pane that ordinary navigation should update (ADR-0009).
///
/// When tmux is attached, targets only the last-focused `thread` pane in the resolved window
/// so neighboring split chats, manual panes, and other windows are never disturbed or
/// clobbered by a broadcast fallback to `browse`.
pub(super) fn target_chat_pane(core: &Core, window_target: Option<&str>) -> Option<OutboundTarget> {
    if let Some(runner) = core.tmux.as_ref() {
        let layout = TmuxLayout::new(runner, core.session.clone());
        let resolved_window = window_target
            .map(str::to_owned)
            .or_else(|| layout.window_id(None));
        if let Some(ref win) = resolved_window {
            let live_panes = layout.list_window_panes(Some(win));
            if let Some(pane) = layout.last_chat_pane(Some(win))
                && !pane.logical_id.is_empty()
                && has_thread_subscriber(core, &pane.logical_id)
            {
                return Some(OutboundTarget::SinglePane {
                    pane_id: pane.logical_id,
                });
            }
            if let Some(last) = core.last_focused_pane_by_window.get(win)
                && live_panes
                    .iter()
                    .any(|p| p.role == "thread" && p.logical_id == *last)
                && has_thread_subscriber(core, last)
            {
                return Some(OutboundTarget::SinglePane {
                    pane_id: last.clone(),
                });
            }
            if let Some(survivor) = live_panes.iter().find(|p| {
                p.role == "thread"
                    && !p.logical_id.is_empty()
                    && has_thread_subscriber(core, &p.logical_id)
            }) {
                return Some(OutboundTarget::SinglePane {
                    pane_id: survivor.logical_id.clone(),
                });
            }
        }
        // Do not broadcast or fall back to an unrelated `browse` pane in another window.
        return None;
    }
    if let Some(win) = window_target
        && let Some(last) = core.last_focused_pane_by_window.get(win)
        && has_thread_subscriber(core, last)
    {
        return Some(OutboundTarget::SinglePane {
            pane_id: last.clone(),
        });
    }
    if let Some(last) = &core.last_focused_pane_id
        && has_thread_subscriber(core, last)
    {
        return Some(OutboundTarget::SinglePane {
            pane_id: last.clone(),
        });
    }
    Some(OutboundTarget::BrowsePanes)
}

fn has_thread_subscriber(core: &Core, target_pane_id: &str) -> bool {
    core.subscribers.iter().any(|s| {
        matches!(
            &s.role,
            SubscriberRole::ThreadPane { pane_id, .. } if pane_id == target_pane_id
        )
    })
}

/// Records the focused chat pane in Hub memory (per window) and the owning tmux window option.
pub(super) fn record_pane_focus(
    core: &mut Core,
    client_id: u64,
    pane_id: &str,
    window_id: Option<&str>,
) {
    let mut resolved_window = window_id.map(str::to_owned);
    if let Some(runner) = core.tmux.as_ref() {
        let layout = TmuxLayout::new(runner, core.session.clone());
        if let Some(win_hint) = window_id.filter(|w| w.starts_with('%')) {
            resolved_window = layout.pane_window_id(win_hint);
        }
        if resolved_window.is_none()
            && let Some(binding) = core.client_windows.get(&client_id)
            && let Some(tp) = binding.tmux_pane_id.as_deref()
        {
            resolved_window = layout.pane_window_id(tp);
        }
        let target_win = resolved_window.clone().or_else(|| layout.window_id(None));
        if let Some(ref win) = target_win {
            let panes = layout.list_window_panes(Some(win));
            if let Some(pane) = panes.iter().find(|p| {
                p.role == "thread"
                    && ((!p.logical_id.is_empty() && p.logical_id == pane_id)
                        || p.tmux_pane_id == pane_id)
            }) {
                let logical = if pane.logical_id.is_empty() {
                    pane_id.to_owned()
                } else {
                    pane.logical_id.clone()
                };
                if pane.active {
                    layout.set_last_chat_pane(win, &pane.tmux_pane_id);
                    core.last_focused_pane_id = Some(logical.clone());
                    core.last_focused_pane_by_window
                        .insert(win.clone(), logical);
                }
                core.client_windows.insert(
                    client_id,
                    ClientWindowBinding {
                        window_id: Some(win.clone()),
                        tmux_pane_id: Some(pane.tmux_pane_id.clone()),
                    },
                );
                return;
            }
            // Do not let an unknown/inactive pane clobber focus state when tmux knows the window.
            return;
        }
    }
    core.last_focused_pane_id = Some(pane_id.to_owned());
    if let Some(win) = resolved_window {
        core.last_focused_pane_by_window
            .insert(win.clone(), pane_id.to_owned());
        core.client_windows.entry(client_id).or_default().window_id = Some(win);
    }
}

/// Toggles, shows/recovers, or hides the left Sidebar for one window and persists its state.
pub(super) fn toggle_window_sidebar(
    core: &mut Core,
    client_id: u64,
    window_id: Option<&str>,
    mode: SidebarToggleMode,
) -> HubResponse {
    let Some(runner) = core.tmux.as_ref() else {
        return HubResponse::Error(
            "Left Sidebar pane toggle requires tmux mode (use /threads or /tree in --no-tmux)."
                .into(),
        );
    };
    let resolved_window = resolve_client_window(core, client_id, window_id);
    let layout = TmuxLayout::new(runner, core.session.clone());
    let win_target = resolved_window.as_deref();
    let stable_suffix = layout
        .window_stable_key(win_target)
        .or_else(|| resolved_window.clone())
        .unwrap_or_else(|| "default".to_owned());
    let win_key = WorkspaceState::scoped_window_key(
        core.tmux_socket.as_deref(),
        &core.session,
        &stable_suffix,
    );
    let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let sidebar_cmd = core
        .sidebar_command_override
        .clone()
        .unwrap_or_else(|| sidebar_pane_command(&core.socket_path));
    let preferred_width = core
        .state_path
        .as_deref()
        .and_then(|p| WorkspaceState::load_from_path(p).ok())
        .map(|s| s.window_sidebar_width_or(&win_key, core.sidebar_width))
        .unwrap_or(core.sidebar_width);

    match layout.toggle_sidebar_in_window(
        win_target,
        mode,
        &directory,
        &sidebar_cmd,
        preferred_width,
    ) {
        Ok((visible, width)) => {
            if let Some(ref state_path) = core.state_path {
                let _ = WorkspaceState::update_file(state_path, |state| {
                    state.set_window_sidebar_visible(&win_key, visible);
                    state.set_window_sidebar_width(&win_key, width);
                });
            }
            HubResponse::Ok
        }
        Err(err) => HubResponse::Error(err),
    }
}

/// Moves focus from Sidebar back to the window's last focused chat pane (ADR-0009).
pub(super) fn focus_last_chat(core: &Core, window_id: Option<&str>) -> HubResponse {
    let Some(runner) = core.tmux.as_ref() else {
        return HubResponse::Ok;
    };
    let layout = TmuxLayout::new(runner, core.session.clone());
    if let Some(pane) = layout.last_chat_pane(window_id) {
        match runner.run(&["select-pane", "-t", &pane.tmux_pane_id]) {
            Ok(out) if out.success => HubResponse::Ok,
            Ok(out) => HubResponse::Error(out.stderr),
            Err(err) => HubResponse::Error(err),
        }
    } else if let Some(win) = window_id {
        let panes = layout.list_window_panes(Some(win));
        if let Some(pane) = panes.iter().find(|p| p.role == "thread") {
            match runner.run(&["select-pane", "-t", &pane.tmux_pane_id]) {
                Ok(out) if out.success => HubResponse::Ok,
                Ok(out) => HubResponse::Error(out.stderr),
                Err(err) => HubResponse::Error(err),
            }
        } else {
            HubResponse::Error("No chat pane found in this window.".into())
        }
    } else {
        match layout.focus_thread_pane() {
            Ok(()) => HubResponse::Ok,
            Err(err) => HubResponse::Error(err),
        }
    }
}

/// Moves focus from a parent chat pane to this window's docked left Sidebar (ADR-0009).
pub(super) fn focus_left_sidebar(core: &Core, window_id: Option<&str>) -> HubResponse {
    let Some(runner) = core.tmux.as_ref() else {
        return HubResponse::Ok;
    };
    let layout = TmuxLayout::new(runner, core.session.clone());
    if let Some(pane) = layout.sidebar_pane_in_window(window_id) {
        match runner.run(&["select-pane", "-t", &pane.tmux_pane_id]) {
            Ok(out) if out.success => HubResponse::Ok,
            Ok(out) => HubResponse::Error(out.stderr),
            Err(err) => HubResponse::Error(err),
        }
    } else {
        HubResponse::Ok
    }
}

/// Reports live docked sidebar presence and tmux window width for the requesting window.
pub(super) fn window_sidebar_state(
    core: &Core,
    client_id: u64,
    window_id: Option<&str>,
) -> HubResponse {
    let Some(runner) = core.tmux.as_ref() else {
        return HubResponse::WindowSidebarState {
            has_sidebar: false,
            window_width: 0,
        };
    };
    let resolved_window = resolve_client_window(core, client_id, window_id);
    let layout = TmuxLayout::new(runner, core.session.clone());
    let win_target = resolved_window.as_deref();
    let has_sidebar = layout.sidebar_pane_in_window(win_target).is_some();
    let window_width = layout.window_width(win_target).unwrap_or(0);
    HubResponse::WindowSidebarState {
        has_sidebar,
        window_width,
    }
}

/// Routes a `SwitchPaneTarget` event to the single active/last-focused chat pane in `window_id`.
#[allow(clippy::too_many_arguments)]
pub(super) fn route_switch_target(
    core: &Core,
    window_id: Option<&str>,
    env_id: String,
    thread_id: Option<String>,
    project_id: Option<String>,
    side_chat_id: Option<String>,
    open_new_side_chat: bool,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    if let Some(target) = target_chat_pane(core, window_id) {
        outgoing.push((
            target,
            HubEvent::SwitchPaneTarget {
                env_id,
                thread_id,
                project_id,
                side_chat_id,
                open_new_side_chat,
                show_startup_art: false,
            },
        ));
    }
}

/// Routes a startup welcome navigation event (preserving startup pixel art) to the active chat
/// pane in `window_id`.
pub(super) fn route_startup_welcome(
    core: &Core,
    window_id: Option<&str>,
    env_id: String,
    project_id: Option<String>,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    if let Some(target) = target_chat_pane(core, window_id) {
        outgoing.push((
            target,
            HubEvent::SwitchPaneTarget {
                env_id,
                thread_id: None,
                project_id,
                side_chat_id: None,
                open_new_side_chat: false,
                show_startup_art: true,
            },
        ));
    }
}

pub(super) fn binary_path_quoted() -> String {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "penguins".to_owned());
    posix_quote(&exe)
}

pub(super) fn sidebar_pane_command(socket_path: &Path) -> String {
    format!(
        "{} __sidebar --socket {}",
        binary_path_quoted(),
        posix_quote(&socket_path.to_string_lossy())
    )
}

fn thread_pane_command(
    socket_path: &Path,
    pane_id: &str,
    env_id: &str,
    thread_id: &str,
    scope: &str,
) -> String {
    format!(
        "{} __thread --socket {} --pane-id {} --env {} --thread {} --scope {}",
        binary_path_quoted(),
        posix_quote(&socket_path.to_string_lossy()),
        posix_quote(pane_id),
        posix_quote(env_id),
        posix_quote(thread_id),
        posix_quote(scope),
    )
}

pub(super) fn scoped_thread_window_tag(env_id: &str, thread_id: &str) -> String {
    if env_id == "local" {
        thread_id.to_owned()
    } else {
        format!("{env_id}:{thread_id}")
    }
}

pub(super) fn prepare_thread_window(
    core: &mut Core,
    env_id: &str,
    thread_id: &str,
) -> Result<(), String> {
    let thread = core
        .environments
        .get_mut(env_id)
        .ok_or_else(|| "Unknown environment".to_owned())
        .and_then(|env| env.fetch_thread(thread_id).map_err(|e| e.to_string()))?;
    let win_tag = scoped_thread_window_tag(env_id, thread_id);
    let win_key = WorkspaceState::scoped_window_key(
        core.tmux_socket.as_deref(),
        &core.session,
        &format!("thread-{win_tag}"),
    );
    let saved_state = core
        .state_path
        .as_deref()
        .and_then(|p| WorkspaceState::load_from_path(p).ok());
    let sidebar_visible = saved_state
        .as_ref()
        .is_none_or(|s| s.window_sidebar_is_visible(&win_key));
    let sidebar_width = saved_state
        .as_ref()
        .map(|s| s.window_sidebar_width_or(&win_key, core.sidebar_width))
        .unwrap_or(core.sidebar_width);
    let runner = core
        .tmux
        .as_ref()
        .ok_or_else(|| "No tmux runner is configured for this Hub.".to_owned())?;
    let layout = TmuxLayout::new(runner, core.session.clone());
    if let Some(win_id) = layout.thread_window_id(&win_tag) {
        layout.select_window_id(&win_id)?;
        core.triage.set_open_window(&win_tag, true);
        return Ok(());
    }
    let raw_dir = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    let directory = if env_id != "local" && !raw_dir.exists() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    } else {
        raw_dir
    };
    core.pane_counter += 1;
    let pane_id = format!("thread-{}", core.pane_counter);
    let sidebar = core
        .sidebar_command_override
        .clone()
        .unwrap_or_else(|| sidebar_pane_command(&core.socket_path));
    let scope = WorkspaceState::tmux_scope_key(core.tmux_socket.as_deref(), &core.session);
    let thread_pane = thread_pane_command(&core.socket_path, &pane_id, env_id, thread_id, &scope);
    let created = layout.promote_thread_with_sidebar(
        &win_tag,
        &pane_id,
        &directory,
        &sidebar,
        &thread_pane,
        sidebar_width,
        sidebar_visible,
    )?;
    if created {
        if let Some(win_id) = layout.thread_window_id(&win_tag) {
            core.last_focused_pane_by_window
                .insert(win_id, pane_id.clone());
        }
        core.last_focused_pane_id = Some(pane_id);
    }
    core.triage.set_open_window(&win_tag, true);
    Ok(())
}

pub(super) fn split_thread_in_tmux(
    core: &mut Core,
    env_id: &str,
    thread_id: &str,
    vertical: bool,
) -> Result<(), String> {
    // ADR-0008: splitting a thread promotes the active thread into a dedicated Thread window
    // (or targets its existing window) and splits a Thread pane, never the Sidebar or manual panes.
    let anchor = core
        .triage
        .sidebar_snapshot()
        .focused_thread_id
        .filter(|focused| core.triage.thread_attention(env_id, focused).is_some())
        .unwrap_or_else(|| thread_id.to_owned());
    prepare_thread_window(core, env_id, &anchor)?;
    let runner = core
        .tmux
        .as_ref()
        .ok_or_else(|| "No tmux runner is configured for this Hub.".to_owned())?;
    let layout = TmuxLayout::new(runner, core.session.clone());
    let win_tag = scoped_thread_window_tag(env_id, &anchor);
    let win_id = layout
        .thread_window_id(&win_tag)
        .ok_or_else(|| format!("Could not resolve thread window for `{anchor}`."))?;
    spawn_chat(core, win_id, env_id, thread_id, vertical)
}

pub(super) fn recover_chat(
    core: &mut Core,
    window: &str,
    env_id: &str,
    thread_id: &str,
) -> Result<(), String> {
    let runner = core.tmux.as_ref().ok_or("Missing tmux runner")?;
    let panes = TmuxLayout::new(runner, core.session.clone()).list_window_panes(Some(window));
    if panes.is_empty() || panes.iter().any(|p| p.role == "thread") {
        return Err("Chat window unavailable or still connecting".into());
    }
    spawn_chat(core, window.to_owned(), env_id, thread_id, true)
}

fn spawn_chat(
    core: &mut Core,
    win_id: String,
    env_id: &str,
    thread_id: &str,
    vertical: bool,
) -> Result<(), String> {
    let thread = core
        .environments
        .get_mut(env_id)
        .ok_or_else(|| "Unknown environment".to_owned())
        .and_then(|env| env.fetch_thread(thread_id).map_err(|e| e.to_string()))?;
    let raw_dir = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    let directory = if env_id != "local" && !raw_dir.exists() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    } else {
        raw_dir
    };
    core.pane_counter += 1;
    let pane_id = format!("split-{}", core.pane_counter);
    let scope = WorkspaceState::tmux_scope_key(core.tmux_socket.as_deref(), &core.session);
    let thread_pane = thread_pane_command(&core.socket_path, &pane_id, env_id, thread_id, &scope);
    let runner = core
        .tmux
        .as_ref()
        .ok_or_else(|| "No tmux runner is configured for this Hub.".to_owned())?;
    let layout = TmuxLayout::new(runner, core.session.clone());
    let _ =
        layout.split_thread_pane(Some(&win_id), vertical, &pane_id, &directory, &thread_pane)?;
    core.last_focused_pane_by_window
        .insert(win_id, pane_id.clone());
    core.last_focused_pane_id = Some(pane_id);
    Ok(())
}
