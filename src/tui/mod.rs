//! Alt-screen Ratatui views and terminal session lifecycle (ADR-0004).
//!
//! # Lifecycle Contract
//! [`TerminalSession`] is an RAII guard that enters raw mode, bracketed paste,
//! alternate screen, and optional mouse capture, restoring every terminal flag
//! unconditionally on [`Drop`] (including early error exits).

pub mod composer;
mod mascot;
pub mod modals;
pub mod review;
pub mod side_chat;
pub mod sidebar;
pub mod standalone;
pub mod thread_pane;
pub mod thread_search;
pub mod tree;

pub use composer::{ComposerAction, ComposerFocus, ComposerState, NewThreadOptions};
pub use modals::{Modal, ModalOutcome, ModalResult, PaletteAction, PendingRequestCard};
pub use review::{ReviewPane, ReviewRenderMode, ReviewWorkspace, run_review_pane_loop};
pub use side_chat::{SideChatBadge, SideChatState};
pub use sidebar::{Sidebar, SidebarRow, run_sidebar_loop};
pub use standalone::{StandaloneHubClient, run_standalone};
pub use thread_pane::{PaneFocus, ThreadPane, run_thread_pane_loop, run_thread_pane_loop_scoped};
pub use tree::{TreeModal, TreeOutcome, TreeSelection};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use std::io;

/// RAII terminal guard for alt-screen TUI views (ADR-0004).
///
/// Restores raw mode, mouse capture, bracketed paste, cursor visibility,
/// and leaves the alternate screen cleanly on Drop even on early errors.
pub struct TerminalSession {
    pub terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mouse_enabled: bool,
}

impl TerminalSession {
    /// Enters raw mode + alternate screen (and optional mouse capture).
    pub fn enter(mouse: bool) -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableFocusChange
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        if mouse && let Err(err) = execute!(io::stdout(), EnableMouseCapture) {
            let _ = execute!(
                io::stdout(),
                DisableFocusChange,
                DisableBracketedPaste,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            return Err(err);
        }
        match Terminal::new(CrosstermBackend::new(io::stdout())) {
            Ok(terminal) => Ok(Self {
                terminal,
                mouse_enabled: mouse,
            }),
            Err(err) => {
                if mouse {
                    let _ = execute!(io::stdout(), DisableMouseCapture);
                }
                let _ = execute!(
                    io::stdout(),
                    DisableFocusChange,
                    DisableBracketedPaste,
                    LeaveAlternateScreen
                );
                let _ = disable_raw_mode();
                Err(err)
            }
        }
    }

    /// Toggles terminal mouse capture at runtime.
    pub fn set_mouse(&mut self, enabled: bool) -> io::Result<()> {
        if enabled == self.mouse_enabled {
            return Ok(());
        }
        if enabled {
            execute!(self.terminal.backend_mut(), EnableMouseCapture)?;
        } else {
            execute!(self.terminal.backend_mut(), DisableMouseCapture)?;
        }
        self.mouse_enabled = enabled;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableFocusChange,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            cursor::Show
        );
        let _ = disable_raw_mode();
    }
}
