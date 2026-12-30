//! Tmux session layout, docked Sidebar, and lazy Thread window promotion (ADR-0005, ADR-0008).
//!
//! # Contracts & Invariants
//! - All session targets use exact tmux matching (`=<session>`) so Penguins never collides with
//!   similarly prefixed user sessions (e.g. `penguins-dev`).
//! - Visual options target the exact Penguins session and its active window (`set-option -t =<session>:`).
//! - **Zero global keybinding mutations:** this module must never invoke `bind-key` or modify
//!   server-wide key tables so the user's `.tmux.conf` remains untouched (ADR-0005).
//! - **Pane-index independence:** resizing captures the Sidebar's `%pane_id` directly via
//!   `-P -F #{pane_id}` so `pane-base-index 1` configs never break layout sizing.
//! - **Lazy Thread windows (ADR-0008):** plain single-pane browsing reuses the `browse` window
//!   in-place; adding a Companion shell, side-by-side split, secondary panel, or explicit window
//!   action promotes the thread into a dedicated `thread-<id>` window with a docked Sidebar.

use super::TmuxRunner;
use crate::protocol::SidebarToggleMode;
use std::path::{Path, PathBuf};

mod review;

/// Live tmux pane metadata queried for ADR-0009 layout preservation and sidebar recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowPaneInfo {
    pub tmux_pane_id: String,
    pub role: String,
    pub logical_id: String,
    pub width: u16,
    pub active: bool,
    pub last: bool,
}

/// A project registered in an [`crate::env::Environment`], used for directory-aware launch routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredProject {
    pub id: String,
    pub root: PathBuf,
}

/// Resolution result when launching `penguins` from a working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    /// Focus or open the matching registered project ID.
    Project(String),
    /// Resume whichever window/thread was last active in the Penguins session.
    Resume,
}

/// Resolves which project (if any) a CLI invocation should focus.
///
/// # Contract
/// - `--resume` always wins and returns [`LaunchTarget::Resume`].
/// - Otherwise checks `requested_project` (or `cwd`) against `projects` after canonicalizing
///   existing paths, matching exact roots or nested subdirectories.
/// - Unmatched directories fall back to [`LaunchTarget::Resume`].
pub fn resolve_launch_target(
    cwd: &Path,
    requested_project: Option<&str>,
    resume: bool,
    projects: &[RegisteredProject],
) -> LaunchTarget {
    if resume {
        return LaunchTarget::Resume;
    }
    let target = requested_project
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.to_path_buf());
    let target = std::fs::canonicalize(&target).unwrap_or(target);
    projects
        .iter()
        .find(|p| {
            let root = std::fs::canonicalize(&p.root).unwrap_or_else(|_| p.root.clone());
            target == root || target.starts_with(root)
        })
        .map(|p| LaunchTarget::Project(p.id.clone()))
        .unwrap_or(LaunchTarget::Resume)
}

/// High-level tmux layout orchestrator parameterized over a testable [`TmuxRunner`] seam.
#[derive(Clone, Debug)]
pub struct TmuxLayout<R> {
    runner: R,
    pub session: String,
}

impl<R: TmuxRunner> TmuxLayout<R> {
    /// Creates a layout controller targeting `session` through `runner`.
    pub fn new(runner: R, session: impl Into<String>) -> Self {
        Self {
            runner,
            session: session.into(),
        }
    }

    fn exact_session(&self) -> String {
        format!("={}", self.session)
    }

    /// Exact target for operations that resolve a window or pane (`=<session>:`).
    ///
    /// On tmux 3.7c, bare `=<session>` can fall back to prefix resolution when tmux expects
    /// a window or pane target; appending `:` anchors lookup strictly to this session's active
    /// window/pane.
    pub(super) fn exact_session_window(&self) -> String {
        format!("={}:", self.session)
    }

    fn exact_window(&self, name: &str) -> String {
        format!("={}:={name}", self.session)
    }

    /// Returns `true` if the target tmux session currently exists on the server.
    pub fn has_session(&self) -> bool {
        let target = self.exact_session();
        self.runner
            .run(&["has-session", "-t", &target])
            .is_ok_and(|out| out.success)
    }

    /// Returns the actual `@window_id` for a promoted thread window matching `@penguins_thread_id`.
    pub fn thread_window_id(&self, thread_id: &str) -> Option<String> {
        let target = self.exact_session();
        let out = self
            .runner
            .run(&[
                "list-windows",
                "-t",
                &target,
                "-F",
                "#{window_id}\t#{@penguins_thread_id}",
            ])
            .ok()?;
        if !out.success {
            return None;
        }
        out.stdout.lines().find_map(|line| {
            let mut parts = line.split('\t');
            let win_id = parts.next()?.trim();
            let tid = parts.next().unwrap_or_default().trim();
            (!win_id.is_empty() && tid == thread_id).then(|| win_id.to_owned())
        })
    }

    /// Returns `true` if `thread_id` currently has a dedicated promoted `Thread window`.
    pub fn has_thread_window(&self, thread_id: &str) -> bool {
        self.thread_window_id(thread_id).is_some()
    }

    /// Returns the actual `@window_id` for the browse window matching `@penguins_window_role == "browse"`.
    pub fn browse_window_id(&self) -> Option<String> {
        let target = self.exact_session();
        let out = self
            .runner
            .run(&[
                "list-windows",
                "-t",
                &target,
                "-F",
                "#{window_id}\t#{@penguins_window_role}",
            ])
            .ok()?;
        if !out.success {
            return None;
        }
        out.stdout.lines().find_map(|line| {
            let mut parts = line.split('\t');
            let win_id = parts.next()?.trim();
            let role = parts.next().unwrap_or_default().trim();
            (!win_id.is_empty() && role == "browse").then(|| win_id.to_owned())
        })
    }

    /// Ensures the Penguins session exists and applies session-scoped visual options.
    pub fn ensure_session(&self) -> Result<(), String> {
        if !self.has_session() {
            self.checked(&["new-session", "-d", "-s", &self.session, "-n", "browse"])?;
        }
        self.set_options()
    }

    /// Attaches to or switches the active tmux client into the Penguins session (ADR-0005).
    ///
    /// Uses `switch-client` when already inside tmux (`inside_tmux == true`) to prevent nested
    /// tmux sessions, and interactive `attach-session` (with inherited TTY) when launched outside.
    pub fn attach(&self, inside_tmux: bool) -> Result<(), String> {
        self.ensure_session()?;
        let target = self.exact_session();
        if inside_tmux {
            self.checked(&["switch-client", "-t", &target])
        } else {
            self.runner
                .run_interactive(&["attach-session", "-t", &target])
        }
    }

    /// Applies session-scoped visual options without mutating global tmux key tables (ADR-0005).
    pub fn set_options(&self) -> Result<(), String> {
        let target = self.exact_session_window();
        for (key, value) in [("status", "on"), ("mouse", "on"), ("remain-on-exit", "off")] {
            self.checked(&["set-option", "-t", &target, key, value])?;
        }
        Ok(())
    }

    /// Ensures the reusable `browse` window exists with a docked Sidebar on the left and a
    /// Thread pane on the right (ADR-0008).
    ///
    /// Creates the session directly with the Sidebar command when absent so no orphan shell
    /// window is left behind, and resizes via the captured Sidebar `%pane_id`.
    pub fn ensure_browse_window(
        &self,
        directory: &Path,
        sidebar_command: &str,
        thread_command: &str,
        sidebar_width: u16,
    ) -> Result<(), String> {
        self.ensure_browse_window_with_sidebar(
            directory,
            sidebar_command,
            thread_command,
            sidebar_width,
            true,
        )
    }

    /// Ensures the reusable `browse` window exists, honoring persisted sidebar visibility and width.
    pub fn ensure_browse_window_with_sidebar(
        &self,
        directory: &Path,
        sidebar_command: &str,
        thread_command: &str,
        sidebar_width: u16,
        sidebar_visible: bool,
    ) -> Result<(), String> {
        let dir = directory.to_string_lossy().into_owned();
        let _ = self.exact_session();
        let first_command = if sidebar_visible {
            sidebar_command
        } else {
            thread_command
        };
        let first_pair = if !self.has_session() {
            let out = self.checked_output(&[
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{window_id}\t#{pane_id}",
                "-s",
                &self.session,
                "-n",
                "browse",
                "-c",
                &dir,
                first_command,
            ])?;
            self.set_options()?;
            out
        } else {
            if self.browse_window_id().is_some() {
                return Ok(());
            }
            let exact_sess_win = self.exact_session_window();
            self.checked_output(&[
                "new-window",
                "-d",
                "-P",
                "-F",
                "#{window_id}\t#{pane_id}",
                "-t",
                &exact_sess_win,
                "-n",
                "browse",
                "-c",
                &dir,
                first_command,
            ])?
        };
        let (win_id, first_pane_id) = split_win_pane(&first_pair);
        let fallback_target = self.exact_window("browse");
        let target = if win_id.is_empty() {
            fallback_target
        } else {
            win_id
        };
        self.checked(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@penguins_window_role",
            "browse",
        ])?;
        if sidebar_visible {
            self.tag_pane_role(&first_pane_id, "sidebar", "sidebar");
            let thread_pane_id = self.checked_output(&[
                "split-window",
                "-h",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &target,
                "-c",
                &dir,
                thread_command,
            ])?;
            self.tag_pane_role(thread_pane_id.trim(), "thread", "browse");
            self.set_last_chat_pane(&target, thread_pane_id.trim());
            self.set_window_sidebar_state(&target, true, sidebar_width);
            self.resize_sidebar_pane(&first_pane_id, sidebar_width);
        } else {
            self.tag_pane_role(&first_pane_id, "thread", "browse");
            self.set_last_chat_pane(&target, &first_pane_id);
            self.set_window_sidebar_state(&target, false, sidebar_width);
        }
        Ok(())
    }

    /// Promotes `thread_id` into a dedicated `thread-<id>` window with a docked Sidebar on the
    /// left, or focuses the existing dedicated window if already promoted (ADR-0008).
    pub fn promote_thread(
        &self,
        thread_id: &str,
        logical_pane_id: &str,
        directory: &Path,
        sidebar_command: &str,
        thread_command: &str,
        sidebar_width: u16,
    ) -> Result<(), String> {
        self.promote_thread_with_sidebar(
            thread_id,
            logical_pane_id,
            directory,
            sidebar_command,
            thread_command,
            sidebar_width,
            true,
        )
        .map(|_| ())
    }

    /// Promotes `thread_id` into a dedicated `thread-<id>` window, honoring persisted sidebar
    /// visibility and width. Returns `Ok(true)` if a new window was created, `Ok(false)` if an
    /// existing window was reused.
    #[allow(clippy::too_many_arguments)]
    pub fn promote_thread_with_sidebar(
        &self,
        thread_id: &str,
        logical_pane_id: &str,
        directory: &Path,
        sidebar_command: &str,
        thread_command: &str,
        sidebar_width: u16,
        sidebar_visible: bool,
    ) -> Result<bool, String> {
        let name = format!("thread-{thread_id}");
        if let Some(existing_id) = self.thread_window_id(thread_id) {
            self.select_window_id(&existing_id)?;
            return Ok(false);
        }
        let dir = directory.to_string_lossy().into_owned();
        let exact_sess_win = self.exact_session_window();
        let pair = self.checked_output(&[
            "new-window",
            "-P",
            "-F",
            "#{window_id}\t#{pane_id}",
            "-t",
            &exact_sess_win,
            "-n",
            &name,
            "-c",
            &dir,
            thread_command,
        ])?;
        let (win_id, thread_pane_id) = split_win_pane(&pair);
        let fallback_target = self.exact_window(&name);
        let target = if win_id.is_empty() {
            fallback_target
        } else {
            win_id
        };
        self.checked(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@penguins_window_role",
            "thread",
        ])?;
        self.checked(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@penguins_thread_id",
            thread_id,
        ])?;
        self.tag_pane_role(&thread_pane_id, "thread", logical_pane_id);
        self.set_last_chat_pane(&target, &thread_pane_id);
        if sidebar_visible {
            let sidebar_pane_id = self.checked_output(&[
                "split-window",
                "-d",
                "-h",
                "-b",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &target,
                "-c",
                &dir,
                sidebar_command,
            ])?;
            self.tag_pane_role(sidebar_pane_id.trim(), "sidebar", "sidebar");
            self.set_window_sidebar_state(&target, true, sidebar_width);
            self.resize_sidebar_pane(&sidebar_pane_id, sidebar_width);
        } else {
            self.set_window_sidebar_state(&target, false, sidebar_width);
        }
        Ok(true)
    }

    /// Opens an additional Thread pane side-by-side in the target window, splitting a Thread
    /// pane rather than the docked Sidebar or a manual pane.
    ///
    /// Follows Vim/Herdr split polarity: `vertical == true` (`v`) creates a side-by-side
    /// left/right split (`tmux -h`), and `vertical == false` (`s`) creates a stacked top/bottom
    /// split (`tmux -v`). Returns the newly created tmux `%pane_id`.
    pub fn split_thread_pane(
        &self,
        window_name: Option<&str>,
        vertical: bool,
        logical_pane_id: &str,
        directory: &Path,
        thread_command: &str,
    ) -> Result<String, String> {
        let flag = if vertical { "-h" } else { "-v" };
        let dir = directory.to_string_lossy().into_owned();
        let target = match window_name {
            Some(name) if name.starts_with('@') => name.to_owned(),
            Some(name) => self.exact_window(name),
            None => self.exact_session_window(),
        };
        let pane_target = self
            .last_chat_pane(Some(&target))
            .map(|p| p.tmux_pane_id)
            .or_else(|| {
                self.list_window_panes(Some(&target))
                    .into_iter()
                    .find(|p| p.role == "thread")
                    .map(|p| p.tmux_pane_id)
            })
            .or_else(|| {
                self.list_window_panes(Some(&target))
                    .into_iter()
                    .find(|p| p.role != "sidebar" && p.role != "review")
                    .map(|p| p.tmux_pane_id)
            })
            .unwrap_or_else(|| target.clone());
        let new_pane_id = self
            .checked_output(&[
                "split-window",
                flag,
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &pane_target,
                "-c",
                &dir,
                thread_command,
            ])?
            .trim()
            .to_owned();
        self.tag_pane_role(&new_pane_id, "thread", logical_pane_id);
        self.set_last_chat_pane(&target, &new_pane_id);
        Ok(new_pane_id)
    }

    /// Moves tmux pane focus off the docked left Sidebar onto the window's last focused chat pane.
    pub fn focus_thread_pane(&self) -> Result<(), String> {
        let target = self.exact_session_window();
        if let Some(pane) = self.last_chat_pane(Some(&target)) {
            return self.checked(&["select-pane", "-t", &pane.tmux_pane_id]);
        }
        self.checked(&["select-pane", "-t", &target, "-R"])
    }

    /// Returns the tmux window ID (`@N`) for the active window (or `window_target`).
    pub fn window_id(&self, window_target: Option<&str>) -> Option<String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&["display-message", "-p", "-t", target, "#{window_id}"])
            .ok()?;
        let trimmed = out.stdout.trim();
        (out.success && !trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// Returns the owning tmux window ID (`@N`) for a specific tmux `%pane_id`.
    pub fn pane_window_id(&self, tmux_pane_id: &str) -> Option<String> {
        let trimmed_pane = tmux_pane_id.trim();
        if trimmed_pane.is_empty() {
            return None;
        }
        let out = self
            .runner
            .run(&["display-message", "-p", "-t", trimmed_pane, "#{window_id}"])
            .ok()?;
        let trimmed = out.stdout.trim();
        (out.success && !trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// Returns a stable key suffix for a window (`browse`, `thread-<id>`, or fallback `@N`).
    pub fn window_stable_key(&self, window_target: Option<&str>) -> Option<String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&[
                "display-message",
                "-p",
                "-t",
                target,
                "#{@penguins_window_role}\t#{@penguins_thread_id}\t#{window_id}",
            ])
            .ok()?;
        if !out.success {
            return None;
        }
        let mut parts = out.stdout.trim().split('\t');
        let role = parts.next().unwrap_or_default().trim();
        let tid = parts.next().unwrap_or_default().trim();
        let win_id = parts.next().unwrap_or_default().trim();
        if role == "browse" {
            Some("browse".to_owned())
        } else if role == "thread" && !tid.is_empty() {
            Some(format!("thread-{tid}"))
        } else if !win_id.is_empty() {
            Some(win_id.to_owned())
        } else {
            None
        }
    }

    /// Returns `true` if the reusable `browse` window currently exists in the session.
    pub fn has_browse_window(&self) -> bool {
        self.browse_window_id().is_some()
    }

    /// Returns the `@penguins_window_role` value for `window_target` (or active window).
    pub fn window_role(&self, window_target: Option<&str>) -> Option<String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&[
                "display-message",
                "-p",
                "-t",
                target,
                "#{@penguins_window_role}",
            ])
            .ok()?;
        let trimmed = out.stdout.trim();
        (out.success && !trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// Returns `true` if `window_target` is a Penguins-managed window (`browse` or `thread`).
    pub fn is_penguins_window(&self, window_target: Option<&str>) -> bool {
        matches!(
            self.window_role(window_target).as_deref(),
            Some("browse" | "thread")
        )
    }

    /// Returns the tmux window width in columns for `window_target` (or active window).
    pub fn window_width(&self, window_target: Option<&str>) -> Option<u16> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&["display-message", "-p", "-t", target, "#{window_width}"])
            .ok()?;
        out.success
            .then(|| out.stdout.trim().parse::<u16>().ok())
            .flatten()
    }

    /// Lists panes in `window_target` (or the session's active window) with Penguins role metadata.
    pub fn list_window_panes(&self, window_target: Option<&str>) -> Vec<WindowPaneInfo> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let Ok(out) = self.runner.run(&[
            "list-panes",
            "-t",
            target,
            "-F",
            "#{pane_id}\t#{@penguins_pane_role}\t#{@penguins_logical_id}\t#{pane_width}\t#{pane_active}\t#{pane_last}",
        ]) else {
            return Vec::new();
        };
        if !out.success {
            return Vec::new();
        }
        out.stdout
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\t');
                let tmux_pane_id = parts.next()?.trim().to_owned();
                if tmux_pane_id.is_empty() {
                    return None;
                }
                let role = parts.next().unwrap_or_default().trim().to_owned();
                let logical_id = parts.next().unwrap_or_default().trim().to_owned();
                let width = parts
                    .next()
                    .and_then(|s| s.trim().parse::<u16>().ok())
                    .unwrap_or(0);
                let active = parts.next().is_some_and(|s| s.trim() == "1");
                let last = parts.next().is_some_and(|s| s.trim() == "1");
                Some(WindowPaneInfo {
                    tmux_pane_id,
                    role,
                    logical_id,
                    width,
                    active,
                    last,
                })
            })
            .collect()
    }

    /// Tags a tmux pane with its Penguins role (`sidebar` or `thread`) and optional logical ID.
    pub fn tag_pane_role(&self, tmux_pane_id: &str, role: &str, logical_id: &str) {
        let trimmed = tmux_pane_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let _ = self.runner.run(&[
            "set-option",
            "-p",
            "-t",
            trimmed,
            "@penguins_pane_role",
            role,
        ]);
        if !logical_id.is_empty() {
            let _ = self.runner.run(&[
                "set-option",
                "-p",
                "-t",
                trimmed,
                "@penguins_logical_id",
                logical_id,
            ]);
        }
    }

    /// Persists sidebar visibility and preferred width as window-scoped tmux options.
    pub fn set_window_sidebar_state(&self, window_target: &str, visible: bool, width: u16) {
        let vis = if visible { "1" } else { "0" };
        let w = width.max(12).to_string();
        let _ = self.runner.run(&[
            "set-option",
            "-w",
            "-t",
            window_target,
            "@penguins_sidebar_visible",
            vis,
        ]);
        let _ = self.runner.run(&[
            "set-option",
            "-w",
            "-t",
            window_target,
            "@penguins_sidebar_width",
            &w,
        ]);
    }

    /// Reads the remembered per-window sidebar visibility (`None` if unset).
    pub fn window_sidebar_visible(&self, window_target: Option<&str>) -> Option<bool> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&[
                "display-message",
                "-p",
                "-t",
                target,
                "#{@penguins_sidebar_visible}",
            ])
            .ok()?;
        match out.stdout.trim() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        }
    }

    /// Reads the remembered per-window sidebar width (`None` if unset).
    pub fn window_sidebar_width(&self, window_target: Option<&str>) -> Option<u16> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let out = self
            .runner
            .run(&[
                "display-message",
                "-p",
                "-t",
                target,
                "#{@penguins_sidebar_width}",
            ])
            .ok()?;
        out.stdout.trim().parse::<u16>().ok().filter(|w| *w >= 12)
    }

    /// Records the last focused chat pane ID for the given window (ADR-0009).
    pub fn set_last_chat_pane(&self, window_target: &str, tmux_pane_id: &str) {
        let trimmed = tmux_pane_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let _ = self.runner.run(&[
            "set-option",
            "-w",
            "-t",
            window_target,
            "@penguins_last_chat_pane_id",
            trimmed,
        ]);
    }

    /// Resolves the target chat pane for ordinary thread switching inside a window (ADR-0009).
    ///
    /// Prefers the active `thread` pane, then tmux-native `#{pane_last}` (works even with
    /// `focus-events off`), then `@penguins_last_chat_pane_id` (if still live and tagged
    /// `thread`), then the first live `thread` pane in the window.
    pub fn last_chat_pane(&self, window_target: Option<&str>) -> Option<WindowPaneInfo> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let panes = self.list_window_panes(Some(target));
        if let Some(active) = panes.iter().find(|p| p.active && p.role == "thread") {
            return Some(active.clone());
        }
        if let Some(last) = panes.iter().find(|p| p.last && p.role == "thread") {
            return Some(last.clone());
        }
        if let Ok(out) = self.runner.run(&[
            "display-message",
            "-p",
            "-t",
            target,
            "#{@penguins_last_chat_pane_id}",
        ]) && out.success
        {
            let recorded = out.stdout.trim();
            if !recorded.is_empty()
                && let Some(pane) = panes
                    .iter()
                    .find(|p| p.tmux_pane_id == recorded && p.role == "thread")
            {
                return Some(pane.clone());
            }
        }
        panes.into_iter().find(|p| p.role == "thread")
    }

    /// Finds the live left Sidebar pane inside `window_target`, if present.
    pub fn sidebar_pane_in_window(&self, window_target: Option<&str>) -> Option<WindowPaneInfo> {
        self.list_window_panes(window_target)
            .into_iter()
            .find(|p| p.role == "sidebar")
    }

    /// Ensures a single recoverable left Sidebar exists in `window_target` without disturbing
    /// manually created panes on either side (ADR-0009).
    pub fn ensure_sidebar_in_window(
        &self,
        window_target: Option<&str>,
        directory: &Path,
        sidebar_command: &str,
        default_width: u16,
    ) -> Result<String, String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        if let Some(existing) = self.sidebar_pane_in_window(Some(target)) {
            let width = existing.width.max(12);
            self.set_window_sidebar_state(target, true, width);
            return Ok(existing.tmux_pane_id);
        }
        let width = self
            .window_sidebar_width(Some(target))
            .unwrap_or(default_width)
            .max(12);
        let width_str = width.to_string();
        let dir = directory.to_string_lossy().into_owned();
        let anchor = self
            .list_window_panes(Some(target))
            .into_iter()
            .next()
            .map(|p| p.tmux_pane_id)
            .unwrap_or_else(|| target.to_owned());
        // `-b -f` places the recovered Sidebar at the full left edge of the window without
        // splitting or moving any neighboring manual panes or chat panes.
        let sidebar_pane_id = self.checked_output(&[
            "split-window",
            "-d",
            "-h",
            "-b",
            "-f",
            "-l",
            &width_str,
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &anchor,
            "-c",
            &dir,
            sidebar_command,
        ])?;
        let sidebar_pane_id = sidebar_pane_id.trim().to_owned();
        self.tag_pane_role(&sidebar_pane_id, "sidebar", "sidebar");
        self.set_window_sidebar_state(target, true, width);
        Ok(sidebar_pane_id)
    }

    /// Hides the left Sidebar pane in `window_target`, remembering its width and leaving all
    /// neighboring panes untouched. Refuses to close the last remaining pane in a window.
    pub fn hide_sidebar_in_window(
        &self,
        window_target: Option<&str>,
    ) -> Result<Option<u16>, String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let panes = self.list_window_panes(Some(target));
        let Some(sidebar) = panes.iter().find(|p| p.role == "sidebar") else {
            self.set_window_sidebar_state(
                target,
                false,
                self.window_sidebar_width(Some(target)).unwrap_or(30),
            );
            return Ok(None);
        };
        if panes.len() <= 1 {
            return Err("Cannot hide the only pane in this window.".into());
        }
        let width = sidebar.width.max(12);
        self.set_window_sidebar_state(target, false, width);
        self.checked(&["kill-pane", "-t", &sidebar.tmux_pane_id])?;
        Ok(Some(width))
    }

    /// Toggles, shows/recovers, or hides the left Sidebar for `window_target` (ADR-0009).
    /// Returns `(visible_now, effective_width)`.
    pub fn toggle_sidebar_in_window(
        &self,
        window_target: Option<&str>,
        mode: SidebarToggleMode,
        directory: &Path,
        sidebar_command: &str,
        default_width: u16,
    ) -> Result<(bool, u16), String> {
        let default_target = self.exact_session_window();
        let target = window_target.unwrap_or(&default_target);
        let has_live = self.sidebar_pane_in_window(Some(target)).is_some();
        let show = match mode {
            SidebarToggleMode::Show => true,
            SidebarToggleMode::Hide => false,
            SidebarToggleMode::Toggle => !has_live,
        };
        if show {
            let _ = self.ensure_sidebar_in_window(
                Some(target),
                directory,
                sidebar_command,
                default_width,
            )?;
            let width = self
                .window_sidebar_width(Some(target))
                .unwrap_or(default_width)
                .max(12);
            Ok((true, width))
        } else {
            let saved = self
                .hide_sidebar_in_window(Some(target))?
                .or_else(|| self.window_sidebar_width(Some(target)))
                .unwrap_or(default_width)
                .max(12);
            Ok((false, saved))
        }
    }

    /// Selects a window by its exact tmux `@window_id` (or target string).
    pub fn select_window_id(&self, window_id: &str) -> Result<(), String> {
        self.checked(&["select-window", "-t", window_id])
    }

    /// Selects the reusable `browse` window resolved by `@penguins_window_role` (even if renamed).
    pub fn select_browse_window(&self) -> Result<(), String> {
        let win_id = self
            .browse_window_id()
            .ok_or_else(|| "Browse window not found.".to_owned())?;
        self.select_window_id(&win_id)
    }

    /// Closes a thread's dedicated tmux window (resolved by `@penguins_thread_id`).
    pub fn close_thread_window(&self, thread_id: &str) -> Result<(), String> {
        let Some(win_id) = self.thread_window_id(thread_id) else {
            return Ok(());
        };
        self.checked(&["kill-window", "-t", &win_id])
    }

    /// Selects a named window inside the Penguins tmux session.
    pub fn focus_window(&self, window: &str) -> Result<(), String> {
        let target = self.exact_window(window);
        self.checked(&["select-window", "-t", &target])
    }

    fn resize_sidebar_pane(&self, pane_id: &str, sidebar_width: u16) {
        let trimmed = pane_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let width = sidebar_width.max(12).to_string();
        let _ = self
            .runner
            .run(&["resize-pane", "-t", trimmed, "-x", &width]);
    }

    pub(super) fn checked(&self, args: &[&str]) -> Result<(), String> {
        self.checked_output(args).map(|_| ())
    }

    pub(super) fn checked_output(&self, args: &[&str]) -> Result<String, String> {
        let output = self.runner.run(args)?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(if output.stderr.is_empty() {
                format!("tmux {} failed", args.first().copied().unwrap_or("command"))
            } else {
                output.stderr
            })
        }
    }
}

fn split_win_pane(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let Some((win, pane)) = trimmed.split_once('\t') {
        (win.trim().to_owned(), pane.trim().to_owned())
    } else {
        (String::new(), trimmed.to_owned())
    }
}
