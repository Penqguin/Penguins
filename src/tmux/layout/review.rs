//! Tmux dedicated review pane splitting, zoom fullscreen, and return focus restoration.

use super::{TmuxLayout, TmuxRunner, WindowPaneInfo};
use std::path::Path;

impl<R: TmuxRunner> TmuxLayout<R> {
    /// Returns `true` if `window_id` belongs to `self.session`.
    pub fn session_has_window(&self, window_id: &str) -> bool {
        let trimmed = window_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let target = self.exact_session();
        let Ok(out) = self
            .runner
            .run(&["list-windows", "-t", &target, "-F", "#{window_id}"])
        else {
            return false;
        };
        out.success && out.stdout.lines().any(|line| line.trim() == trimmed)
    }

    /// Validates that `review_pane_id` is a live `review` pane inside `window_target` (or active
    /// window in `self.session`), failing closed on stale, cross-window, cross-session, or
    /// non-review panes.
    pub fn validate_review_pane_in_window(
        &self,
        window_target: Option<&str>,
        review_pane_id: &str,
    ) -> Result<(String, Vec<WindowPaneInfo>), String> {
        let pane_id = review_pane_id.trim();
        if pane_id.is_empty() {
            return Err("Missing review tmux pane ID.".into());
        }
        let resolved_win = match window_target.map(str::trim).filter(|w| !w.is_empty()) {
            Some(wt) => self
                .window_id(Some(wt))
                .ok_or_else(|| format!("Tmux window `{wt}` was not found."))?,
            None => self
                .window_id(None)
                .ok_or_else(|| "Active tmux window was not found.".to_owned())?,
        };
        if !self.session_has_window(&resolved_win) {
            return Err(format!(
                "Tmux window `{resolved_win}` is not in session `{}`.",
                self.session
            ));
        }
        let pane_win = self
            .pane_window_id(pane_id)
            .ok_or_else(|| format!("Review pane `{pane_id}` is no longer live."))?;
        if pane_win != resolved_win {
            return Err(format!(
                "Review pane `{pane_id}` belongs to window `{pane_win}`, expected `{resolved_win}`."
            ));
        }
        let panes = self.list_window_panes(Some(&resolved_win));
        let Some(live_pane) = panes.iter().find(|p| p.tmux_pane_id == pane_id) else {
            return Err(format!(
                "Review pane `{pane_id}` was not found in window `{resolved_win}`."
            ));
        };
        if live_pane.role != "review" {
            return Err(format!(
                "Refusing review pane operation on `{pane_id}` with role `{}`.",
                live_pane.role
            ));
        }
        Ok((resolved_win, panes))
    }

    /// Finds the dedicated review pane in `window_target`, if one is currently open.
    pub fn review_pane_in_window(&self, window_target: Option<&str>) -> Option<WindowPaneInfo> {
        self.list_window_panes(window_target)
            .into_iter()
            .find(|p| p.role == "review")
    }

    /// Returns the currently active pane inside `window_target`.
    pub fn active_pane_in_window(&self, window_target: Option<&str>) -> Option<WindowPaneInfo> {
        self.list_window_panes(window_target)
            .into_iter()
            .find(|p| p.active)
    }

    /// Returns `true` when `window_target` is currently zoomed (`#{window_zoomed_flag} == 1`).
    pub fn is_window_zoomed(&self, window_target: Option<&str>) -> bool {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        self.runner
            .run(&[
                "display-message",
                "-p",
                "-t",
                target,
                "#{window_zoomed_flag}",
            ])
            .is_ok_and(|out| out.success && out.stdout.trim() == "1")
    }

    /// Opens a dedicated review pane beside the conversation in `window_target`, leaving
    /// manual splits, Sidebar, and other Thread panes intact.
    pub fn open_review_pane_in_window(
        &self,
        window_target: Option<&str>,
        logical_pane_id: &str,
        directory: &Path,
        review_command: &str,
    ) -> Result<String, String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);

        if let Some(existing) = self.review_pane_in_window(Some(target)) {
            self.checked(&["select-pane", "-t", &existing.tmux_pane_id])?;
            return Ok(existing.tmux_pane_id);
        }

        if self.is_window_zoomed(Some(target)) {
            let _ = self.checked(&["resize-pane", "-Z", "-t", target]);
        }

        let panes = self.list_window_panes(Some(target));
        let anchor = self
            .last_chat_pane(Some(target))
            .map(|p| p.tmux_pane_id)
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| p.role == "thread")
                    .map(|p| p.tmux_pane_id.clone())
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| p.role != "sidebar" && p.role != "review")
                    .map(|p| p.tmux_pane_id.clone())
            })
            .unwrap_or_else(|| target.to_owned());

        let dir = directory.to_string_lossy().into_owned();
        let new_pane_id = self
            .checked_output(&[
                "split-window",
                "-h",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &anchor,
                "-c",
                &dir,
                review_command,
            ])?
            .trim()
            .to_owned();
        self.checked(&[
            "set-option",
            "-p",
            "-t",
            &new_pane_id,
            "@penguins_pane_role",
            "review",
        ])?;
        self.checked(&[
            "set-option",
            "-p",
            "-t",
            &new_pane_id,
            "@penguins_logical_id",
            logical_pane_id,
        ])?;
        Ok(new_pane_id)
    }

    /// Toggles tmux zoom fullscreen on the review pane without destroying neighboring panes.
    pub fn toggle_review_fullscreen(
        &self,
        window_target: Option<&str>,
        review_pane_id: &str,
    ) -> Result<bool, String> {
        let (win_id, _panes) =
            self.validate_review_pane_in_window(window_target, review_pane_id)?;
        let was_zoomed = self.is_window_zoomed(Some(&win_id));
        self.checked(&["select-pane", "-t", review_pane_id])?;
        self.checked(&["resize-pane", "-Z", "-t", review_pane_id])?;
        Ok(!was_zoomed)
    }

    /// Unzooms the review pane if zoomed and returns focus to `preferred_return_pane` (or the
    /// window's last chat pane), optionally closing `review_pane_id`.
    pub fn return_from_review(
        &self,
        window_target: Option<&str>,
        review_pane_id: &str,
        preferred_return_pane: Option<&str>,
        close_pane: bool,
    ) -> Result<(), String> {
        let (win_id, panes) = self.validate_review_pane_in_window(window_target, review_pane_id)?;
        if close_pane && panes.len() <= 1 {
            return Err("Cannot close the only pane in this tmux window.".into());
        }
        if self.is_window_zoomed(Some(&win_id)) {
            self.checked(&["resize-pane", "-Z", "-t", review_pane_id])?;
        }
        let return_target = preferred_return_pane
            .filter(|id| {
                !id.trim().is_empty()
                    && *id != review_pane_id
                    && panes.iter().any(|p| p.tmux_pane_id == *id)
            })
            .map(str::to_owned)
            .or_else(|| {
                self.last_chat_pane(Some(&win_id))
                    .filter(|p| p.tmux_pane_id != review_pane_id)
                    .map(|p| p.tmux_pane_id)
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| p.tmux_pane_id != review_pane_id && p.role == "thread")
                    .map(|p| p.tmux_pane_id.clone())
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| p.tmux_pane_id != review_pane_id && p.role != "sidebar")
                    .map(|p| p.tmux_pane_id.clone())
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| p.tmux_pane_id != review_pane_id)
                    .map(|p| p.tmux_pane_id.clone())
            });

        if close_pane {
            if let Some(ref ret) = return_target {
                let _ = self.checked(&["select-pane", "-t", ret]);
            }
            self.checked(&["kill-pane", "-t", review_pane_id])?;
            return Ok(());
        }

        if let Some(ref ret) = return_target {
            self.checked(&["select-pane", "-t", ret])?;
        }
        Ok(())
    }
}
