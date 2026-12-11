//! Terminal clipboard integration via OSC 52 (with tmux DCS passthrough) and local fallbacks.
//!
//! # Contract
//! - [`format_osc52`] encodes UTF-8 text as Base64 in an OSC 52 escape sequence, automatically
//!   wrapping it in tmux DCS passthrough when running inside `$TMUX` (working over SSH & WSL).
//! - [`Clipboard::copy_text`] always emits OSC 52 first and optionally invokes a testable
//!   [`LocalClipboard`] fallback (`pbcopy`, `wl-copy`, `xclip`, `clip.exe`), preserving OSC 52
//!   success even if local clipboard utilities are unavailable.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::io::{self, Write};
use std::process::{Command, Stdio};

/// Encodes UTF-8 `text` as Base64 inside an OSC 52 clipboard sequence.
///
/// When `in_tmux` is true, wraps the OSC 52 payload in a tmux DCS passthrough
/// envelope (`\x1bPtmux;\x1b...\x1b\\`) with doubled ESC prefix.
pub fn format_osc52(text: &str, in_tmux: bool) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    let osc = format!("\x1b]52;c;{encoded}\x07");
    if in_tmux {
        format!("\x1bPtmux;\x1b{osc}\x1b\\")
    } else {
        osc
    }
}

/// Result of a clipboard copy attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOutcome {
    pub osc52_written: bool,
    pub local_copied: bool,
    pub local_error: Option<String>,
}

/// Testable seam for local OS clipboard utilities (`pbcopy`, `wl-copy`, `xclip`, `clip.exe`).
pub trait LocalClipboard: Send + Sync {
    fn copy(&self, text: &str) -> Result<(), String>;
}

type CommandRunner = dyn Fn(&str, &[&str], &str) -> Result<(), String> + Send + Sync;

/// Local clipboard fallback trying platform-native utilities in priority order.
pub struct SystemLocalClipboard {
    runner: Box<CommandRunner>,
    candidates: Vec<(&'static str, &'static [&'static str])>,
}

impl Default for SystemLocalClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemLocalClipboard {
    /// Creates a `SystemLocalClipboard` using detected OS / display candidates.
    pub fn new() -> Self {
        Self {
            runner: Box::new(run_clipboard_command),
            candidates: default_candidates(),
        }
    }

    /// Creates a `SystemLocalClipboard` with an injectable command runner for testing.
    pub fn with_runner<F>(
        candidates: Vec<(&'static str, &'static [&'static str])>,
        runner: F,
    ) -> Self
    where
        F: Fn(&str, &[&str], &str) -> Result<(), String> + Send + Sync + 'static,
    {
        Self {
            runner: Box::new(runner),
            candidates,
        }
    }

    /// Returns the ordered list of local clipboard command candidates for the current environment.
    pub fn candidates(&self) -> &[(&'static str, &'static [&'static str])] {
        &self.candidates
    }
}

impl LocalClipboard for SystemLocalClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        let mut last_err = None;
        for &(program, args) in &self.candidates {
            match (self.runner)(program, args, text) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = Some(format!("{program}: {err}")),
            }
        }
        Err(last_err.unwrap_or_else(|| "no local clipboard tool available".to_owned()))
    }
}

fn default_candidates() -> Vec<(&'static str, &'static [&'static str])> {
    let mut list: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if cfg!(target_os = "macos") {
        list.push(("pbcopy", &[]));
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        list.push(("wl-copy", &[]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        list.push(("xclip", &["-selection", "clipboard"]));
    }
    if cfg!(target_os = "windows") || std::env::var_os("WSL_DISTRO_NAME").is_some() {
        list.push(("clip.exe", &[]));
    }
    // Ensure remaining known tools stay available as fallbacks if env vars are absent.
    for candidate in [
        ("pbcopy", &[][..]),
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
        ("clip.exe", &[][..]),
    ] {
        if !list.iter().any(|existing| existing.0 == candidate.0) {
            list.push(candidate);
        }
    }
    list
}

fn run_clipboard_command(program: &str, args: &[&str], text: &str) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("write stdin: {e}"))?;
    }
    let status = child.wait().map_err(|e| format!("wait: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exited with {status}"))
    }
}

/// Clipboard helper combining OSC 52 terminal escape output and optional local fallback.
pub struct Clipboard {
    fallback: Box<dyn LocalClipboard>,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            fallback: Box::new(SystemLocalClipboard::new()),
        }
    }
}

impl Clipboard {
    /// Creates a `Clipboard` using the system local clipboard fallback.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a `Clipboard` with a custom local clipboard fallback implementation.
    pub fn with_fallback(fallback: Box<dyn LocalClipboard>) -> Self {
        Self { fallback }
    }

    /// Writes OSC 52 to `writer` and optionally invokes the configured local fallback.
    pub fn copy_with_fallback(
        &self,
        text: &str,
        writer: &mut impl Write,
        in_tmux: bool,
        use_local_fallback: bool,
    ) -> io::Result<CopyOutcome> {
        let local = use_local_fallback.then_some(self.fallback.as_ref());
        Self::copy_text(text, writer, in_tmux, local)
    }

    /// Emits OSC 52 (with optional tmux DCS passthrough) to `writer` and optionally
    /// invokes `local_fallback`.
    pub fn copy_text(
        text: &str,
        writer: &mut impl Write,
        in_tmux: bool,
        local_fallback: Option<&dyn LocalClipboard>,
    ) -> io::Result<CopyOutcome> {
        let seq = format_osc52(text, in_tmux);
        writer.write_all(seq.as_bytes())?;
        writer.flush()?;

        let (local_copied, local_error) = match local_fallback {
            Some(backend) => match backend.copy(text) {
                Ok(()) => (true, None),
                Err(err) => (false, Some(err)),
            },
            None => (false, None),
        };

        Ok(CopyOutcome {
            osc52_written: true,
            local_copied,
            local_error,
        })
    }

    /// Convenience helper detecting `$TMUX` and writing OSC 52 to stdout.
    pub fn copy_to_stdout(&self, text: &str, use_local_fallback: bool) -> io::Result<CopyOutcome> {
        let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
        let mut stdout = io::stdout().lock();
        self.copy_with_fallback(text, &mut stdout, in_tmux, use_local_fallback)
    }
}
