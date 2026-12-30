//! Dedicated tmux review pane wrapper and alt-screen event loop (`penguins __review`).

use super::{ReviewAction, ReviewRenderMode, ReviewWorkspace};
use crate::config::Config;
use crate::protocol::{HubClient, HubEvent, HubRequest, HubResponse};
use crate::review::ReviewScope;
use crate::tui::TerminalSession;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::time::Duration;

/// Dedicated tmux review pane wrapper (`penguins __review`).
pub struct ReviewPane {
    pub pane_id: String,
    pub tmux_pane_id: Option<String>,
    pub workspace: ReviewWorkspace,
    pub should_quit: bool,
}

impl ReviewPane {
    pub fn new(pane_id: String, config: &Config) -> Self {
        Self {
            pane_id,
            tmux_pane_id: std::env::var("TMUX_PANE").ok().filter(|s| !s.is_empty()),
            workspace: ReviewWorkspace::new(
                ReviewRenderMode::TmuxPane { zoomed: false },
                config.mouse,
                true,
            ),
            should_quit: false,
        }
    }

    pub fn sync_initial(
        &mut self,
        env_id: &str,
        thread_id: Option<&str>,
        scope: Option<ReviewScope>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.sync_initial_target(env_id, thread_id, scope, None, client)
    }

    fn sync_initial_target(
        &mut self,
        env_id: &str,
        thread_id: Option<&str>,
        scope: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        if let Some(ref tp) = self.tmux_pane_id {
            let _ = client.request(HubRequest::BindClientWindow {
                window_id: None,
                tmux_pane_id: Some(tp.clone()),
            });
        }
        let _ = client.request(HubRequest::SubscribeReview {
            pane_id: self.pane_id.clone(),
            env_id: env_id.to_owned(),
            thread_id: thread_id.map(str::to_owned),
        })?;
        if let Some(tid) = thread_id {
            let _ = self
                .workspace
                .open_for(env_id, tid, scope, fallback_turn_id, client);
        }
        Ok(())
    }

    pub fn apply_hub_event(&mut self, event: HubEvent, client: &mut dyn HubClient) {
        match event {
            HubEvent::OpenReviewTarget {
                env_id,
                thread_id,
                scope,
                fallback_turn_id,
            } => {
                let _ = self.workspace.open_respecting_pin(
                    &env_id,
                    &thread_id,
                    scope,
                    fallback_turn_id,
                    client,
                );
            }
            HubEvent::FollowReviewTarget { env_id, thread_id } => {
                self.workspace.follow_thread(&env_id, &thread_id, client);
            }
            HubEvent::Notice(msg) | HubEvent::Error(msg) => {
                self.workspace.set_toast(msg);
            }
            HubEvent::Shutdown => {
                self.should_quit = true;
            }
            _ => {}
        }
    }

    pub fn handle_action(&mut self, action: ReviewAction, client: &mut dyn HubClient) {
        match action {
            ReviewAction::None => {}
            ReviewAction::ToggleFullscreen => {
                match client.request(HubRequest::ToggleReviewFullscreen {
                    window_id: None,
                    tmux_pane_id: self.tmux_pane_id.clone(),
                }) {
                    Ok(HubResponse::ReviewFullscreen { zoomed }) => {
                        self.workspace.mode = ReviewRenderMode::TmuxPane { zoomed };
                    }
                    Ok(HubResponse::Error(err)) => self.workspace.set_toast(err),
                    Err(err) => self.workspace.set_toast(err),
                    _ => {}
                }
            }
            ReviewAction::Return { close_pane } => {
                match client.request(HubRequest::ReturnFromReview {
                    window_id: None,
                    tmux_pane_id: self.tmux_pane_id.clone(),
                    close_pane,
                }) {
                    Ok(HubResponse::Error(err)) => self.workspace.set_toast(err),
                    Err(err) => self.workspace.set_toast(err),
                    Ok(_) => {
                        self.workspace.mode = ReviewRenderMode::TmuxPane { zoomed: false };
                        if close_pane {
                            self.should_quit = true;
                        }
                    }
                }
            }
        }
    }
}

/// Runs the alt-screen dedicated tmux review pane loop (`penguins __review`).
pub fn run_review_pane_loop(
    mut client: Box<dyn HubClient>,
    config: Config,
    pane_id: String,
    env_id: String,
    thread_id: Option<String>,
    scope: Option<ReviewScope>,
    fallback_turn_id: Option<String>,
) -> Result<(), String> {
    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("enter alt-screen: {e}"))?;
    let mut pane = ReviewPane::new(pane_id, &config);
    if let Err(err) = pane.sync_initial_target(
        &env_id,
        thread_id.as_deref(),
        scope,
        fallback_turn_id,
        client.as_mut(),
    ) {
        pane.workspace.set_toast(err);
    }

    loop {
        if pane.should_quit {
            return Ok(());
        }
        session
            .terminal
            .draw(|frame| pane.workspace.render(frame, frame.area()))
            .map_err(|e| format!("draw review pane: {e}"))?;

        loop {
            match client.poll_event(Duration::from_millis(0)) {
                Ok(Some(ev)) => {
                    pane.apply_hub_event(ev, client.as_mut());
                    if pane.should_quit {
                        return Ok(());
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    pane.workspace
                        .set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    break;
                }
            }
        }

        if event::poll(Duration::from_millis(40)).map_err(|e| format!("poll event: {e}"))? {
            match event::read().map_err(|e| format!("read event: {e}"))? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let action = pane.workspace.handle_key(key, client.as_mut());
                    pane.handle_action(action, client.as_mut());
                }
                Event::Mouse(mouse) => {
                    let action = pane.workspace.handle_mouse(mouse, client.as_mut());
                    pane.handle_action(action, client.as_mut());
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else {
            match client.poll_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => pane.apply_hub_event(ev, client.as_mut()),
                Ok(None) => {}
                Err(err) => {
                    pane.workspace
                        .set_toast(format!("Hub disconnected ({err}) — retrying…"));
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }
}
