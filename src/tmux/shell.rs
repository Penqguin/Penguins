//! Companion shell spawning, safe POSIX quoting, active-job detection, and worktree checks.
//!
//! # Safety Contracts
//! - Remote Companion shell commands always terminate SSH option parsing with `--` and wrap
//!   both the host and remote working directory with [`posix_quote`] so dash-prefixed hosts,
//!   spaces, quotes, or shell metacharacters cannot inject flags or commands over SSH.
//! - [`is_clean_worktree`] and [`remove_clean_local_worktree`] fail closed: any git error or
//!   non-empty porcelain output refuses removal (never passing `--force`).
//! - [`list_active_shell_jobs`] filters out idle login shells and Penguins' own panes
//!   (`penguins`), while treating active SSH panes conservatively as running jobs and
//!   propagating tmux inspection failures on existing windows.

use super::TmuxRunner;
use std::path::Path;
use std::process::Command;

/// Builds the `tmux split-window` argument vector for opening a Companion shell in `directory`.
///
/// When `ssh_host` is `None`, opens a local shell in `directory`. When `Some(host)` is provided
/// and non-empty, spawns `ssh -t -- <quoted_host> 'cd <quoted_dir> && exec "$SHELL" -l'`.
pub fn shell_command(ssh_host: Option<&str>, directory: &Path) -> Result<Vec<String>, String> {
    let dir = directory.to_string_lossy();
    match ssh_host {
        None => Ok(vec!["split-window".into(), "-c".into(), dir.into_owned()]),
        Some(host) if !host.trim().is_empty() => {
            let remote = format!("cd {} && exec \"$SHELL\" -l", posix_quote(&dir));
            let command = format!(
                "ssh -t -- {} {}",
                posix_quote(host.trim()),
                posix_quote(&remote)
            );
            Ok(vec![
                "split-window".into(),
                "-c".into(),
                ".".into(),
                command,
            ])
        }
        _ => Err("This environment has no SSH host configured for a Companion shell.".into()),
    }
}

/// Safely wraps `value` in POSIX single quotes, escaping embedded single quotes.
pub fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Spawns a Companion shell split in the current tmux window.
pub fn spawn_companion<R: TmuxRunner>(
    runner: &R,
    ssh_host: Option<&str>,
    directory: &Path,
) -> Result<(), String> {
    let args = shell_command(ssh_host, directory)?;
    let refs: Vec<_> = args.iter().map(String::as_str).collect();
    let output = runner.run(&refs)?;
    if output.success {
        Ok(())
    } else {
        Err(if output.stderr.is_empty() {
            "Could not open Companion shell.".into()
        } else {
            output.stderr
        })
    }
}

/// Spawns a Companion shell split inside an explicitly targeted tmux window (using exact `=` target).
pub fn spawn_companion_in_window<R: TmuxRunner + ?Sized>(
    runner: &R,
    target: &str,
    ssh_host: Option<&str>,
    directory: &Path,
) -> Result<(), String> {
    let mut args = shell_command(ssh_host, directory)?;
    args.insert(1, "-t".into());
    args.insert(2, target.into());
    let refs: Vec<_> = args.iter().map(String::as_str).collect();
    let output = runner.run(&refs)?;
    if output.success {
        Ok(())
    } else {
        Err(if output.stderr.is_empty() {
            "Could not open Companion shell.".into()
        } else {
            output.stderr
        })
    }
}

/// Lists active non-idle jobs running inside `thread_id`'s dedicated Thread window.
///
/// # Contract
/// - Returns `Ok(vec![])` when `thread_id` has no dedicated window.
/// - Excludes idle local login shells (`sh`, `bash`, `zsh`, `fish`, etc.) and Penguins' own
///   Sidebar/Thread panes (`penguins`).
/// - Treats `ssh` panes conservatively as active jobs since remote activity cannot be inspected.
/// - Propagates tmux errors if the window exists but `list-panes` fails.
pub fn list_active_shell_jobs<R: TmuxRunner + ?Sized>(
    runner: &R,
    session: &str,
    thread_id: &str,
) -> Result<Vec<String>, String> {
    let exact_session = format!("={session}");
    let windows = runner.run(&[
        "list-windows",
        "-t",
        &exact_session,
        "-F",
        "#{window_id}\t#{@penguins_thread_id}",
    ])?;
    if !windows.success {
        return Err(if windows.stderr.is_empty() {
            "Could not inspect tmux windows for running shell jobs.".into()
        } else {
            windows.stderr
        });
    }
    let Some(window) = windows.stdout.lines().find_map(|line| {
        let mut parts = line.split('\t');
        let win_id = parts.next()?.trim();
        let tid = parts.next().unwrap_or_default().trim();
        (!win_id.is_empty() && tid == thread_id).then(|| win_id.to_owned())
    }) else {
        return Ok(Vec::new());
    };
    let output = runner.run(&["list-panes", "-t", &window, "-F", "#{pane_current_command}"])?;
    if !output.success {
        return Err(if output.stderr.is_empty() {
            format!("Could not inspect panes in thread window `{thread_id}`.")
        } else {
            output.stderr
        });
    }
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|command| {
            !command.is_empty()
                && !matches!(
                    *command,
                    "penguins"
                        | "sh"
                        | "bash"
                        | "zsh"
                        | "fish"
                        | "tmux"
                        | "login"
                        | "-sh"
                        | "-bash"
                        | "-zsh"
                        | "-fish"
                )
        })
        .map(str::to_owned)
        .collect())
}

/// Returns `Ok(true)` only when `path` is a clean git worktree; any git failure fails closed.
pub fn is_clean_worktree(path: &Path) -> Result<bool, String> {
    let output = Command::new("git")
        .args([
            "-C",
            path.to_string_lossy().as_ref(),
            "status",
            "--porcelain",
        ])
        .output()
        .map_err(|e| format!("could not inspect worktree: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(output.stdout.is_empty())
}

/// Verifies `path` is a clean git worktree and removes it without `--force`.
///
/// Fails closed if `path` has uncommitted changes, untracked files, or cannot be inspected.
pub fn remove_clean_local_worktree(path: &Path) -> Result<(), String> {
    if !is_clean_worktree(path)? {
        return Err(format!(
            "Refusing to remove dirty worktree `{}`. Commit or discard changes first.",
            path.display()
        ));
    }
    let output = Command::new("git")
        .args([
            "-C",
            path.to_string_lossy().as_ref(),
            "worktree",
            "remove",
            ".",
        ])
        .output()
        .map_err(|e| format!("could not remove worktree: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}
