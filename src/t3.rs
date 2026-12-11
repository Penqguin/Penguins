//! Thin `t3` host CLI helpers for local bearer-session issuance, revocation, and command UUIDs.
//!
//! Under ADR-0006, all data reads, subscriptions, and mutations flow through
//! [`crate::env::Environment`] WebSocket RPC rather than shelling out to `t3`. This module
//! holds only the minimal local CLI helpers used for auth session lifecycle and UUID generation.

use serde::Deserialize;
use std::io;
use std::process::{Command, Output, Stdio};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A scoped bearer session issued by the local `t3 auth session issue` CLI.
///
/// Automatically revokes the session on [`Drop`] when `session_id` is non-empty.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSession {
    pub token: String,
    pub session_id: String,
}

impl ReadSession {
    /// Issues a bearer session granting the requested capability `scopes` for `ttl`.
    pub fn issue_scopes(scopes: &[&str], ttl: &str) -> Result<Self> {
        let mut args = vec!["auth", "session", "issue"];
        for scope in scopes {
            args.push("--scope");
            args.push(scope);
        }
        args.extend(["--ttl", ttl, "--label", "Penguins", "--json"]);
        let output = run(&args)?;
        if !output.status.success() {
            return Err("Could not authenticate Penguins with the local T3 Code server.".into());
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|_| "T3 Code returned an invalid auth session payload.".into())
    }
}

impl Drop for ReadSession {
    fn drop(&mut self) {
        if self.session_id.is_empty() {
            return;
        }
        let _ = run(&["auth", "session", "revoke", "--", &self.session_id]);
    }
}

/// Generates a fresh lowercase UUID for T3 Code `commandId` / `messageId` fields.
pub fn command_id() -> Result<String> {
    let output = Command::new("uuidgen").output()?;
    if !output.status.success() {
        return Err("Could not create a T3 Code command ID.".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn run(args: &[&str]) -> Result<Output> {
    let child = Command::new("t3")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "The T3 Code CLI (t3) was not found on PATH.".to_owned()
            } else {
                format!("Could not start the T3 Code CLI: {error}")
            }
        })?;
    Ok(child.wait_with_output()?)
}
