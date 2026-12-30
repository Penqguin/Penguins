//! Penguins — a tmux-backed terminal workspace and alt-screen TUI for T3 Code.
//!
//! # Architecture
//!
//! Penguins follows a split-mode hybrid architecture documented in `CONTEXT.md`
//! and `docs/adr/`:
//!
//! - **Tmux multiplexing ([`tmux`], ADR-0004, ADR-0005, ADR-0008):** Runs as a
//!   `penguins` session on the user's default tmux server (`switch-client` when
//!   inside tmux, `attach-session` outside) with session-scoped styling and zero
//!   global `bind-key` mutations. Plain single-pane browsing reuses a window
//!   in-place; adding a Companion shell, secondary split, side-by-side Thread
//!   pane, or explicit pin promotes the thread to a dedicated Thread window.
//! - **Session-scoped Hub daemon ([`hub`], ADR-0007):** Owns one persistent
//!   WebSocket per [`env::Environment`], refreshes bearer tokens, maintains
//!   live [`triage::TriageEngine`] state, enforces ADR-0003 request rechecks,
//!   and serves Sidebar and Thread panes over a `0600` Unix domain socket.
//! - **Environment RPC seam ([`mod@env`], ADR-0006):** All reads, subscriptions, and
//!   mutations go through [`env::Environment`], keeping local-first execution
//!   compatible with future direct remote T3 Code connections.
//! - **Alt-screen TUI ([`tui`], [`clipboard`], ADR-0004):** Thin Ratatui clients
//!   implementing the docked Sidebar, alt-screen Thread pane, fast-path `/new`
//!   composer pills, OSC 52 clipboard copy, and `--no-tmux` standalone mode.

pub mod clipboard;
pub mod commands;
pub mod config;
pub mod env;
pub mod files;
pub mod hub;
pub mod keybindings;
pub mod markdown;
pub mod models;
pub mod protocol;
pub mod requests;
pub mod review;
pub mod skills;
pub mod state;
pub mod t3;
pub mod t3_cli;
pub mod theme;
pub mod tmux;
pub mod triage;
pub mod tui;

/// Strips terminal control characters other than newline and tab so untrusted
/// server strings cannot inject terminal escape sequences.
pub fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

/// Sanitizes `text` via [`terminal_text`] and collapses all whitespace runs to
/// single spaces for single-line headers, status strips, and pickers.
pub fn one_line(text: &str) -> String {
    terminal_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
