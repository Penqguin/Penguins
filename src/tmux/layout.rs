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
use std::path::{Path, PathBuf};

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
    fn exact_session_window(&self) -> String {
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

    /// Returns `true` if `thread_id` currently has a dedicated promoted `Thread window`.
    pub fn has_thread_window(&self, thread_id: &str) -> bool {
        let target = self.exact_session();
        self.runner
            .run(&[
                "list-windows",
                "-t",
                &target,
                "-F",
                "#{@penguins_thread_id}",
            ])
            .is_ok_and(|out| out.success && out.stdout.lines().any(|id| id == thread_id))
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
        let dir = directory.to_string_lossy().into_owned();
        let exact_sess = self.exact_session();
        let sidebar_pane_id = if !self.has_session() {
            let out = self.checked_output(&[
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                &self.session,
                "-n",
                "browse",
                "-c",
                &dir,
                sidebar_command,
            ])?;
            self.set_options()?;
            out
        } else {
            let output = self.runner.run(&[
                "list-windows",
                "-t",
                &exact_sess,
                "-F",
                "#{@penguins_window_role}",
            ])?;
            if output.stdout.lines().any(|line| line == "browse") {
                return Ok(());
            }
            let exact_sess_win = self.exact_session_window();
            self.checked_output(&[
                "new-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &exact_sess_win,
                "-n",
                "browse",
                "-c",
                &dir,
                sidebar_command,
            ])?
        };
        let target = self.exact_window("browse");
        self.checked(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@penguins_window_role",
            "browse",
        ])?;
        self.checked(&[
            "split-window",
            "-h",
            "-t",
            &target,
            "-c",
            &dir,
            thread_command,
        ])?;
        self.resize_sidebar_pane(&sidebar_pane_id, sidebar_width);
        Ok(())
    }

    /// Promotes `thread_id` into a dedicated `thread-<id>` window with a docked Sidebar on the
    /// left, or focuses the existing dedicated window if already promoted (ADR-0008).
    pub fn promote_thread(
        &self,
        thread_id: &str,
        directory: &Path,
        sidebar_command: &str,
        thread_command: &str,
        sidebar_width: u16,
    ) -> Result<(), String> {
        let name = format!("thread-{thread_id}");
        let target = self.exact_window(&name);
        if self.has_thread_window(thread_id) {
            return self.checked(&["select-window", "-t", &target]);
        }
        let dir = directory.to_string_lossy().into_owned();
        let exact_sess_win = self.exact_session_window();
        self.checked(&[
            "new-window",
            "-t",
            &exact_sess_win,
            "-n",
            &name,
            "-c",
            &dir,
            thread_command,
        ])?;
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
        self.resize_sidebar_pane(&sidebar_pane_id, sidebar_width);
        Ok(())
    }

    /// Opens an additional Thread pane side-by-side in the target window, splitting the Thread
    /// pane area rather than the docked Sidebar.
    ///
    /// Follows Vim/Herdr split polarity: `vertical == true` (`v`) creates a side-by-side
    /// left/right split (`tmux -h`), and `vertical == false` (`s`) creates a stacked top/bottom
    /// split (`tmux -v`).
    pub fn split_thread_pane(
        &self,
        window_name: Option<&str>,
        vertical: bool,
        directory: &Path,
        thread_command: &str,
    ) -> Result<(), String> {
        let flag = if vertical { "-h" } else { "-v" };
        let dir = directory.to_string_lossy().into_owned();
        let target = match window_name {
            Some(name) => self.exact_window(name),
            None => self.exact_session_window(),
        };
        let pane_target = self
            .runner
            .run(&["list-panes", "-t", &target, "-F", "#{pane_id}"])
            .ok()
            .filter(|out| out.success)
            .and_then(|out| out.stdout.lines().last().map(str::to_owned))
            .unwrap_or(target);
        self.checked(&[
            "split-window",
            flag,
            "-t",
            &pane_target,
            "-c",
            &dir,
            thread_command,
        ])
    }

    /// Moves tmux pane focus off the docked left Sidebar onto the adjacent Thread pane.
    pub fn focus_thread_pane(&self) -> Result<(), String> {
        let target = self.exact_session_window();
        self.checked(&["select-pane", "-t", &target, "-R"])
    }

    /// Selects the reusable `browse` window inside the Penguins tmux session.
    pub fn select_browse_window(&self) -> Result<(), String> {
        let target = self.exact_window("browse");
        self.checked(&["select-window", "-t", &target])
    }

    /// Closes a thread's dedicated tmux window (and any Companion shells in it) if one exists.
    pub fn close_thread_window(&self, thread_id: &str) -> Result<(), String> {
        if !self.has_thread_window(thread_id) {
            return Ok(());
        }
        let target = self.exact_window(&format!("thread-{thread_id}"));
        self.checked(&["kill-window", "-t", &target])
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
        let width = sidebar_width.max(20).to_string();
        let _ = self
            .runner
            .run(&["resize-pane", "-t", trimmed, "-x", &width]);
    }

    fn checked(&self, args: &[&str]) -> Result<(), String> {
        self.checked_output(args).map(|_| ())
    }

    fn checked_output(&self, args: &[&str]) -> Result<String, String> {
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
