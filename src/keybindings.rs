//! Configurable keyboard shortcuts for navigation and chat areas.
//!
//! Defaults follow `docs/plan/chat-navigation.md`:
//! - `sidebar`: `Ctrl+S` (`/sidebar`)
//! - `side_chat`: `Ctrl+G` (`/side`)
//! - `new_side_chat`: `Alt+N` (`/side new`)
//! - `threads`: `Ctrl+F` (`/threads`)
//! - `tree`: `Ctrl+T` (`/tree`)
//! - `review`: `Ctrl+R` (`/review`)
//! - `focus_left`: `Alt+Left`
//! - `focus_right`: `Alt+Right`

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};

/// Secret-free configurable navigation shortcut strings stored in `[shortcuts]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutsConfig {
    pub sidebar: String,
    pub side_chat: String,
    pub new_side_chat: String,
    pub threads: String,
    pub tree: String,
    pub review: String,
    pub focus_left: String,
    pub focus_right: String,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        Self {
            sidebar: "Ctrl+S".to_owned(),
            side_chat: "Ctrl+G".to_owned(),
            new_side_chat: "Alt+N".to_owned(),
            threads: "Ctrl+F".to_owned(),
            tree: "Ctrl+T".to_owned(),
            review: "Ctrl+R".to_owned(),
            focus_left: "Alt+Left".to_owned(),
            focus_right: "Alt+Right".to_owned(),
        }
    }
}

/// Parsed single key chord (modifiers + code) used for runtime matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyChord {
    pub modifiers: KeyModifiers,
    pub code: KeyCode,
}

impl KeyChord {
    /// Parses chord strings such as `Ctrl+S`, `Alt+N`, `Alt+Left`, `Ctrl+F`, `F2`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("Shortcut cannot be empty".to_owned());
        }
        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("Invalid shortcut `{spec}`"));
        }
        let Some((last, mod_parts)) = parts.split_last() else {
            return Err(format!("Missing key in shortcut `{spec}`"));
        };
        let mut modifiers = KeyModifiers::empty();
        for part in mod_parts {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "c" => modifiers |= KeyModifiers::CONTROL,
                "alt" | "meta" | "opt" | "option" | "m" => modifiers |= KeyModifiers::ALT,
                "shift" | "s" => modifiers |= KeyModifiers::SHIFT,
                other => return Err(format!("Unknown modifier `{other}` in shortcut `{spec}`")),
            }
        }
        let code = parse_key_code(last)?;
        Ok(Self { modifiers, code })
    }

    /// Returns `true` when `event` matches this chord (case-insensitive for ASCII letters).
    pub fn matches(&self, event: KeyEvent) -> bool {
        let expected_code = match self.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        let actual_code = match event.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        if expected_code != actual_code {
            return false;
        }
        // Include SHIFT strictly when CONTROL or ALT is present so shifted overrides
        // (e.g., Ctrl+Shift+S) are never shadowed by unshifted defaults (e.g., Ctrl+S).
        let mask = if self.modifiers.contains(KeyModifiers::SHIFT)
            || self
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            || !matches!(self.code, KeyCode::Char(c) if c.is_ascii_alphabetic())
        {
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT
        } else {
            KeyModifiers::CONTROL | KeyModifiers::ALT
        };
        (event.modifiers & mask) == (self.modifiers & mask)
    }
}

fn parse_key_code(token: &str) -> Result<KeyCode, String> {
    let lower = token.to_ascii_lowercase();
    let code = match lower.as_str() {
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "space" => KeyCode::Char(' '),
        "backspace" | "bs" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        _ if lower.starts_with('f') && lower.len() >= 2 => {
            let num = lower[1..]
                .parse::<u8>()
                .map_err(|_| format!("Unknown key `{token}`"))?;
            KeyCode::F(num)
        }
        _ => {
            let mut chars = token.chars();
            let Some(ch) = chars.next() else {
                return Err(format!("Unknown key `{token}`"));
            };
            if chars.next().is_some() {
                return Err(format!("Unknown key `{token}`"));
            }
            KeyCode::Char(ch.to_ascii_lowercase())
        }
    };
    Ok(code)
}

/// Logical navigation actions bound through [`ShortcutsConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutAction {
    ToggleSidebar,
    ToggleSideChat,
    NewSideChat,
    OpenThreads,
    OpenTree,
    OpenReview,
    FocusLeft,
    FocusRight,
}

/// Compiled runtime keymap derived from [`ShortcutsConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledShortcuts {
    pub sidebar: KeyChord,
    pub side_chat: KeyChord,
    pub new_side_chat: KeyChord,
    pub threads: KeyChord,
    pub tree: KeyChord,
    pub review: KeyChord,
    pub focus_left: KeyChord,
    pub focus_right: KeyChord,
    pub labels: ShortcutsConfig,
}

impl Default for CompiledShortcuts {
    fn default() -> Self {
        Self::from_config(&ShortcutsConfig::default())
    }
}

impl CompiledShortcuts {
    /// Compiles configured shortcuts, falling back per-binding to its default if invalid.
    pub fn from_config(config: &ShortcutsConfig) -> Self {
        let defaults = ShortcutsConfig::default();
        let compile = |value: &str, fallback: &str| -> (KeyChord, String) {
            match KeyChord::parse(value) {
                Ok(chord) => (chord, value.trim().to_owned()),
                Err(_) => (
                    KeyChord::parse(fallback).expect("default shortcut must parse"),
                    fallback.to_owned(),
                ),
            }
        };
        let (sidebar, sidebar_label) = compile(&config.sidebar, &defaults.sidebar);
        let (side_chat, side_chat_label) = compile(&config.side_chat, &defaults.side_chat);
        let (new_side_chat, new_side_chat_label) =
            compile(&config.new_side_chat, &defaults.new_side_chat);
        let (threads, threads_label) = compile(&config.threads, &defaults.threads);
        let (tree, tree_label) = compile(&config.tree, &defaults.tree);
        let (review, review_label) = compile(&config.review, &defaults.review);
        let (focus_left, focus_left_label) = compile(&config.focus_left, &defaults.focus_left);
        let (focus_right, focus_right_label) = compile(&config.focus_right, &defaults.focus_right);
        Self {
            sidebar,
            side_chat,
            new_side_chat,
            threads,
            tree,
            review,
            focus_left,
            focus_right,
            labels: ShortcutsConfig {
                sidebar: sidebar_label,
                side_chat: side_chat_label,
                new_side_chat: new_side_chat_label,
                threads: threads_label,
                tree: tree_label,
                review: review_label,
                focus_left: focus_left_label,
                focus_right: focus_right_label,
            },
        }
    }

    /// Resolves a key event to a configured navigation action, checking SHIFT-qualified chords
    /// before unshifted chords so more-specific overrides always win.
    pub fn match_action(&self, event: KeyEvent) -> Option<ShortcutAction> {
        let bindings = [
            (&self.sidebar, ShortcutAction::ToggleSidebar),
            (&self.side_chat, ShortcutAction::ToggleSideChat),
            (&self.new_side_chat, ShortcutAction::NewSideChat),
            (&self.threads, ShortcutAction::OpenThreads),
            (&self.tree, ShortcutAction::OpenTree),
            (&self.review, ShortcutAction::OpenReview),
            (&self.focus_left, ShortcutAction::FocusLeft),
            (&self.focus_right, ShortcutAction::FocusRight),
        ];
        for (chord, action) in bindings {
            if chord.modifiers.contains(KeyModifiers::SHIFT) && chord.matches(event) {
                return Some(action);
            }
        }
        for (chord, action) in bindings {
            if !chord.modifiers.contains(KeyModifiers::SHIFT) && chord.matches(event) {
                return Some(action);
            }
        }
        None
    }
}
