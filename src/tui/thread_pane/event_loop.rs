use super::ThreadPane;
use crate::config::Config;
use crate::protocol::{HubClient, HubEvent};
use crate::tui::TerminalSession;
use ratatui::crossterm::event::{self, Event, KeyEventKind, MouseEventKind};
use std::time::Duration;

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
    pane.review.change_watch_enabled = true;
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
        pane.poll_local_cli_jobs(client);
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
