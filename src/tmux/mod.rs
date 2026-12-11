//! Tmux execution seam and concrete CLI adapter (ADR-0004, ADR-0005, ADR-0008).
//!
//! # Contract
//! - [`TmuxRunner`] is the sole seam through which layout and Companion shell operations
//!   invoke `tmux`, enabling deterministic unit and end-to-end tests via fake runners.
//! - [`TmuxRunner::run`] captures stdout/stderr for control commands; [`TmuxRunner::run_interactive`]
//!   inherits the controlling terminal's stdin/stdout/stderr so `attach-session` works
//!   interactively outside tmux.
//! - [`RealTmux`] targets the user's default tmux server by default (`socket: None`) and
//!   passes `-L <name>` only when an explicit isolated socket is requested (ADR-0005).

pub mod layout;
pub mod shell;

use std::process::{Command, Stdio};

/// Captured output from a non-interactive `tmux` control command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

/// Execution seam for `tmux` CLI invocations.
pub trait TmuxRunner: Send + Sync {
    /// Runs a non-interactive `tmux` subcommand and captures its output.
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String>;

    /// Runs an interactive `tmux` command (such as `attach-session`) with an inherited TTY.
    ///
    /// Fake test runners inherit the default implementation delegating to [`Self::run`].
    fn run_interactive(&self, args: &[&str]) -> Result<(), String> {
        let output = self.run(args)?;
        if output.success {
            Ok(())
        } else {
            Err(if output.stderr.is_empty() {
                format!("tmux {} failed", args.first().copied().unwrap_or("command"))
            } else {
                output.stderr
            })
        }
    }
}

impl<T: TmuxRunner + ?Sized> TmuxRunner for &T {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        (**self).run(args)
    }

    fn run_interactive(&self, args: &[&str]) -> Result<(), String> {
        (**self).run_interactive(args)
    }
}

impl<T: TmuxRunner + ?Sized> TmuxRunner for Box<T> {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        (**self).run(args)
    }

    fn run_interactive(&self, args: &[&str]) -> Result<(), String> {
        (**self).run_interactive(args)
    }
}

/// Concrete [`TmuxRunner`] invoking the `tmux` binary on `PATH`.
#[derive(Clone, Debug, Default)]
pub struct RealTmux {
    pub socket: Option<String>,
}

impl RealTmux {
    pub fn new(socket: Option<String>) -> Self {
        Self { socket }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("tmux");
        if let Some(socket) = &self.socket {
            command.args(["-L", socket]);
        }
        command
    }
}

impl TmuxRunner for RealTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        let output = self
            .command()
            .args(args)
            .output()
            .map_err(|e| format!("could not run tmux: {e}"))?;
        Ok(TmuxOutput {
            stdout: String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            success: output.status.success(),
        })
    }

    fn run_interactive(&self, args: &[&str]) -> Result<(), String> {
        let status = self
            .command()
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("could not attach tmux: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "tmux {} exited with {status}",
                args.first().copied().unwrap_or("command")
            ))
        }
    }
}
