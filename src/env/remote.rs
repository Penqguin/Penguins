//! Opt-in read-only remote [`Environment`] adapter (ADR-0006, ADR-0013).
//!
//! # Security & Isolation Contracts
//! - Credentials are NEVER read from `config.toml` and NEVER logged or formatted in errors.
//! - On macOS, tokens are resolved from the Keychain (`security find-generic-password`) first,
//!   falling back to a private credential file (`0600` regular file, non-symlink) for headless
//!   setups. Other platforms use the private credential file fallback directly.
//! - Remote Environment IDs must be valid, unique, and must not reuse reserved ID `local`.
//! - Endpoints are connected via [`LocalEnvironment::connect_remote`] and authenticated (via
//!   handshake and initial shell fetch) before being exposed to Hub/Triage.
//! - Mutations are denied by an explicit read-only allowlist directly inside [`Environment`]
//!   and at Hub dispatch so even direct Hub callers cannot perform remote writes or trigger
//!   local fallback.
//! - Expired credentials (`EnvironmentError::Auth` or auth-rejection failures) close tracked
//!   subscriptions immediately while leaving local Environments uninterrupted.

use super::local::LocalEnvironment;
use super::{EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot};
use crate::config::RemoteEnvironmentConfig;
use crate::protocol::{
    BranchInfo, CreateSideChatSpec, CreateThreadSpec, EnvironmentKind, EnvironmentSummary,
    InteractionMode, ModelCatalogEntry, ModelSelection, RequestResponse, RuntimeMode,
    ThreadSnapshotData,
};
use crate::requests::RequestSnapshot;
use crate::skills::Skill;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::time::Duration;

/// macOS Keychain generic-password service name for remote Penguins Environment tokens.
pub const KEYCHAIN_SERVICE: &str = "penguins.remote";

/// Whether a real TLS transport backend is compiled into this binary.
///
/// Kept `false` until a TLS dependency (candidate: `tungstenite`'s
/// `rustls-tls-native-roots`) is explicitly approved and added to `Cargo.toml` (ADR-0016).
pub const REMOTE_TLS_COMPILED: bool = false;

/// Default opt-in state for remote TLS (`allow_remote_tls`), fail-closed to `false`.
pub const REMOTE_TLS_DEFAULT_OPT_IN: bool = false;

/// Default per-Environment opt-in state for remote writes (`allow_writes`), fail-closed to `false`.
pub const REMOTE_WRITES_DEFAULT_OPT_IN: bool = false;

/// Enforces the L6 / ADR-0016 fail-closed TLS opt-in and build-gate check for `scheme`.
///
/// Never downgrades to plaintext `http://`/`ws://` and never disables certificate verification.
pub fn check_remote_tls_gate(scheme: &str, allow_remote_tls: bool) -> Result<(), EnvironmentError> {
    let scheme_lower = scheme.trim_end_matches("://").to_ascii_lowercase();
    if !matches!(scheme_lower.as_str(), "https" | "wss") {
        return Err(EnvironmentError::Unsupported(format!(
            "Unsupported origin scheme `{scheme_lower}://`; only `http://`/`ws://` (loopback only) or `https://`/`wss://` (TLS transport currently unavailable) are recognized."
        )));
    }
    if !REMOTE_TLS_COMPILED {
        let opt_in_state = if allow_remote_tls {
            "even with `allow_remote_tls = true`"
        } else {
            "`allow_remote_tls` defaults to `false`"
        };
        return Err(EnvironmentError::Unsupported(format!(
            "TLS transport (`{scheme_lower}://`) is unavailable ({opt_in_state}): no TLS backend is compiled into this build. Real TLS requires a separately approved dependency (candidate: tungstenite `rustls-tls-native-roots`) and ADR-0013 Phase 3 qualification; plaintext downgrade and certificate-verification bypass are disabled."
        )));
    }
    if !allow_remote_tls {
        return Err(EnvironmentError::Unsupported(format!(
            "TLS transport (`{scheme_lower}://`) is disabled until `allow_remote_tls = true` is explicitly opted in (ADR-0016)."
        )));
    }
    Ok(())
}

/// Enforces the ADR-0016 fail-closed write gate for a remote Environment.
///
/// Always reports `read-only` and `no local fallback` while remote writes remain disabled
/// pending real `wss://` TLS, explicit opt-in, visible destination confirmation, and
/// ADR-0013 Phase 3 qualification.
pub fn check_remote_writes_gate(
    env_id: &str,
    operation: &str,
    allow_writes: bool,
) -> Result<(), EnvironmentError> {
    let opt_in_state = if allow_writes {
        "even with `allow_writes = true`: real `wss://` TLS, visible destination confirmation, and ADR-0013 Phase 3 qualification have not passed"
    } else {
        "`allow_writes` defaults to `false` until real `wss://` TLS, explicit opt-in, visible destination confirmation, and ADR-0013 Phase 3 checks pass"
    };
    Err(EnvironmentError::Unsupported(format!(
        "Remote Environment `{env_id}` is read-only ({operation} is disabled; {opt_in_state} — no local fallback)."
    )))
}

/// Credential material wrapped so accidental `Debug` formatting never exposes secret bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(token: impl Into<String>) -> Result<Self, EnvironmentError> {
        let token = token.into();
        if token.trim().is_empty() {
            return Err(EnvironmentError::Auth("Remote credential is empty.".into()));
        }
        Ok(Self(token))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

/// Validates that a configured remote Environment ID is safe, non-empty, and not `local`.
pub fn validate_remote_env_id(id: &str) -> Result<(), EnvironmentError> {
    if id.is_empty() {
        return Err(EnvironmentError::Rejected(
            "Remote Environment ID cannot be empty.".into(),
        ));
    }
    if id.eq_ignore_ascii_case("local") {
        return Err(EnvironmentError::Rejected(
            "Remote Environment ID cannot reuse reserved ID `local`.".into(),
        ));
    }
    if id.starts_with('-')
        || id.starts_with('.')
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(EnvironmentError::Rejected(format!(
            "Invalid remote Environment ID `{id}`."
        )));
    }
    Ok(())
}

/// Returns the default private credential file path for `env_id` (headless fallback).
pub fn default_credential_path(env_id: &str) -> Result<PathBuf, EnvironmentError> {
    validate_remote_env_id(env_id)?;
    let config_root = if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        PathBuf::from(xdg)
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".config")
    } else {
        return Err(EnvironmentError::Auth(format!(
            "Could not locate config directory for remote Environment `{env_id}` credential."
        )));
    };
    Ok(config_root
        .join("penguins")
        .join("credentials")
        .join(format!("{env_id}.token")))
}

/// Loads a remote bearer token from a secret-free external credential file (exact `0600` on Unix).
///
/// Refuses symlinks, non-regular files, TOCTOU swaps, and any mode other than `0600`.
pub fn load_credential_file(path: &Path) -> Result<SecretToken, EnvironmentError> {
    use std::io::Read;
    let lmeta = fs::symlink_metadata(path).map_err(|_| {
        EnvironmentError::Auth(format!(
            "Could not read credential file metadata at `{}`.",
            path.display()
        ))
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(EnvironmentError::Auth(format!(
            "Refusing symlink credential file `{}`.",
            path.display()
        )));
    }
    if !lmeta.is_file() {
        return Err(EnvironmentError::Auth(format!(
            "Refusing non-regular credential file `{}`.",
            path.display()
        )));
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW on macOS (0x0100) prevents following a symlink swapped in before open().
        opts.custom_flags(0x0100);
    }
    let mut file = opts.open(path).map_err(|_| {
        EnvironmentError::Auth(format!(
            "Could not open credential file at `{}`.",
            path.display()
        ))
    })?;
    let fmeta = file.metadata().map_err(|_| {
        EnvironmentError::Auth(format!(
            "Could not inspect open credential file `{}`.",
            path.display()
        ))
    })?;
    if !fmeta.is_file() {
        return Err(EnvironmentError::Auth(format!(
            "Refusing non-regular credential file `{}`.",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if (fmeta.dev(), fmeta.ino()) != (lmeta.dev(), lmeta.ino()) {
            return Err(EnvironmentError::Auth(format!(
                "Credential file `{}` changed while opening.",
                path.display()
            )));
        }
        let mode = fmeta.permissions().mode() & 0o7777;
        if mode != 0o600 {
            return Err(EnvironmentError::Auth(format!(
                "Refusing credential file `{}` with mode {:04o}; exact chmod 600 required.",
                path.display(),
                mode
            )));
        }
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw).map_err(|_| {
        EnvironmentError::Auth(format!(
            "Could not read credential file at `{}`.",
            path.display()
        ))
    })?;
    SecretToken::new(raw.trim())
}

#[cfg(target_os = "macos")]
fn load_macos_keychain_token(
    service: &str,
    account: &str,
) -> Result<Option<SecretToken>, EnvironmentError> {
    let output = match Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(EnvironmentError::Auth(format!(
                "Could not invoke macOS Keychain for remote Environment `{account}`."
            )));
        }
    };
    if output.status.success() {
        let raw = String::from_utf8(output.stdout).map_err(|_| {
            EnvironmentError::Auth(format!(
                "macOS Keychain entry for remote Environment `{account}` is not valid UTF-8."
            ))
        })?;
        return SecretToken::new(raw.trim_end_matches(['\r', '\n'])).map(Some);
    }
    // Exit code 44 is errSecItemNotFound -> allow fallback to private 0600 file.
    if output.status.code() == Some(44) {
        return Ok(None);
    }
    Err(EnvironmentError::Auth(format!(
        "macOS Keychain lookup failed for remote Environment `{account}`."
    )))
}

#[cfg(not(target_os = "macos"))]
fn load_macos_keychain_token(
    _service: &str,
    _account: &str,
) -> Result<Option<SecretToken>, EnvironmentError> {
    Ok(None)
}

/// Resolves a remote Environment bearer token using an injectable Keychain lookup and a lazy
/// fallback path resolver (so missing config-directory variables never block a Keychain hit).
pub fn resolve_remote_credential_lazy<F, P>(
    env_id: &str,
    keychain_lookup: F,
    credential_path: P,
) -> Result<SecretToken, EnvironmentError>
where
    F: FnOnce(&str) -> Result<Option<SecretToken>, EnvironmentError>,
    P: FnOnce(&str) -> Result<PathBuf, EnvironmentError>,
{
    validate_remote_env_id(env_id)?;
    if let Some(token) = keychain_lookup(env_id)? {
        return Ok(token);
    }
    let path = credential_path(env_id)?;
    load_credential_file(&path)
}

/// Resolves a remote Environment bearer token using an injectable Keychain lookup followed by
/// the private `0600` credential file fallback.
pub fn resolve_remote_credential_with<F>(
    env_id: &str,
    keychain_lookup: F,
    credential_file: &Path,
) -> Result<SecretToken, EnvironmentError>
where
    F: FnOnce(&str) -> Result<Option<SecretToken>, EnvironmentError>,
{
    resolve_remote_credential_lazy(env_id, keychain_lookup, |_| Ok(credential_file.to_owned()))
}

/// Resolves a remote Environment bearer token via macOS Keychain (when available) with a
/// private `0600` credential file fallback for headless Linux/WSL/SSH setups.
pub fn resolve_remote_credential(env_id: &str) -> Result<SecretToken, EnvironmentError> {
    resolve_remote_credential_lazy(
        env_id,
        |account| load_macos_keychain_token(KEYCHAIN_SERVICE, account),
        default_credential_path,
    )
}

/// Removes any exact occurrences of `secret` from diagnostic text before surfacing it to users.
pub fn sanitize_diagnostic(message: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(tok) if message.contains(tok) => message.replace(tok, "[REDACTED]"),
        _ => message.to_owned(),
    }
}

/// Returns `true` when `message` clearly indicates an HTTP/RPC authentication or authorization rejection.
pub fn is_auth_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "unauthorized",
        "forbidden",
        "invalid bearer",
        "invalid token",
        "token expired",
        "credential expired",
        "credentials expired",
        "authentication failed",
        "auth failed",
        "http error: 401",
        "http error: 403",
        "status: 401",
        "status: 403",
        "status 401",
        "status 403",
        "401 unauthorized",
        "403 forbidden",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || lower.ends_with(" 401")
        || lower.ends_with(" 403")
}

/// Sanitizes `err` against `secret` and promotes auth-rejection transport/rejection errors to `Auth`.
pub fn classify_remote_error(err: EnvironmentError, secret: Option<&str>) -> EnvironmentError {
    let cleaned = sanitize_diagnostic(&err.to_string(), secret);
    match err {
        EnvironmentError::Auth(_) => EnvironmentError::Auth(cleaned),
        EnvironmentError::Transport(_) | EnvironmentError::Rejected(_)
            if is_auth_rejection(&cleaned) =>
        {
            EnvironmentError::Auth(cleaned)
        }
        EnvironmentError::Unavailable(_) => EnvironmentError::Unavailable(cleaned),
        EnvironmentError::Rejected(_) => EnvironmentError::Rejected(cleaned),
        EnvironmentError::Unconfirmed(_) => EnvironmentError::Unconfirmed(cleaned),
        EnvironmentError::Unsupported(_) => EnvironmentError::Unsupported(cleaned),
        EnvironmentError::Transport(_) => EnvironmentError::Transport(cleaned),
        EnvironmentError::SideChatPending {
            target_thread_id, ..
        } => EnvironmentError::SideChatPending {
            target_thread_id,
            reason: cleaned,
        },
        EnvironmentError::SideChatUnconfirmed {
            target_thread_id, ..
        } => EnvironmentError::SideChatUnconfirmed {
            target_thread_id,
            reason: cleaned,
        },
        EnvironmentError::SideChatTargetMissing {
            target_thread_id, ..
        } => EnvironmentError::SideChatTargetMissing {
            target_thread_id,
            reason: cleaned,
        },
    }
}

/// Connects to a configured remote Environment via [`LocalEnvironment::connect_remote`],
/// wraps it in [`ReadOnlyRemoteEnvironment`], and verifies authentication via an initial
/// `fetch_shell` before returning.
pub fn connect_authenticated_remote(
    config: &RemoteEnvironmentConfig,
    credential: SecretToken,
) -> Result<ReadOnlyRemoteEnvironment<LocalEnvironment>, EnvironmentError> {
    validate_remote_env_id(&config.id)?;
    let label = if config.label.trim().is_empty() {
        config.id.as_str()
    } else {
        config.label.trim()
    };
    let secret = credential.expose().to_owned();
    let inner = LocalEnvironment::connect_remote(
        &config.id,
        label,
        &config.origin,
        &secret,
        config.ssh_host.clone(),
    )
    .map_err(|err| classify_remote_error(err, Some(&secret)))?;
    let mut remote = ReadOnlyRemoteEnvironment::new(
        config.id.clone(),
        label.to_owned(),
        config.ssh_host.clone(),
        credential,
        inner,
    );
    // Authenticate and verify initial shell state before registering in Hub/Triage.
    remote.fetch_shell()?;
    Ok(remote)
}

/// Loads all valid, authenticated remote Environments from `config.toml` entries.
///
/// Rejects invalid/reserved (`local`) IDs, duplicates, missing/permissive credentials, and
/// unauthenticated endpoints while preserving startup for local and other valid Environments.
/// Returns `(connected_environments, sanitized_warnings)`.
pub fn load_remote_environments(
    configs: &[RemoteEnvironmentConfig],
) -> (Vec<Box<dyn Environment>>, Vec<String>) {
    load_remote_environments_with(configs, resolve_remote_credential)
}

/// Same as [`load_remote_environments`] with an injectable credential resolver (for tests).
pub fn load_remote_environments_with<F>(
    configs: &[RemoteEnvironmentConfig],
    mut resolve_credential: F,
) -> (Vec<Box<dyn Environment>>, Vec<String>)
where
    F: FnMut(&str) -> Result<SecretToken, EnvironmentError>,
{
    let mut envs: Vec<Box<dyn Environment>> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    seen_ids.insert("local".to_owned());

    for cfg in configs {
        if let Err(err) = validate_remote_env_id(&cfg.id) {
            warnings.push(format!("Skipping remote Environment: {err}"));
            continue;
        }
        let canonical = cfg.id.to_ascii_lowercase();
        if !seen_ids.insert(canonical) {
            warnings.push(format!(
                "Skipping duplicate remote Environment ID `{}`.",
                cfg.id
            ));
            continue;
        }
        let credential = match resolve_credential(&cfg.id) {
            Ok(token) => token,
            Err(err) => {
                warnings.push(format!("Skipping remote Environment `{}`: {err}", cfg.id));
                continue;
            }
        };
        let secret = credential.expose().to_owned();
        match connect_authenticated_remote(cfg, credential) {
            Ok(remote) => envs.push(Box::new(remote)),
            Err(err) => {
                let cleaned = sanitize_diagnostic(&err.to_string(), Some(&secret));
                warnings.push(format!(
                    "Skipping remote Environment `{}`: {cleaned}",
                    cfg.id
                ));
            }
        }
    }

    (envs, warnings)
}

/// Read-only wrapper enforcing ADR-0013 trust-boundary isolation around any remote [`Environment`].
pub struct ReadOnlyRemoteEnvironment<E> {
    inner: E,
    env_id: String,
    label: String,
    ssh_host: Option<String>,
    credential: Option<SecretToken>,
    authenticated: bool,
    tracked_threads: BTreeSet<String>,
}

impl<E: Environment> ReadOnlyRemoteEnvironment<E> {
    /// Creates a read-only remote wrapper. Credentials are validated before loading data.
    pub fn new(
        env_id: impl Into<String>,
        label: impl Into<String>,
        ssh_host: Option<String>,
        credential: SecretToken,
        inner: E,
    ) -> Self {
        Self {
            inner,
            env_id: env_id.into(),
            label: label.into(),
            ssh_host,
            credential: Some(credential),
            authenticated: true,
            tracked_threads: BTreeSet::new(),
        }
    }

    /// Simulates or records credential expiry, revoking the underlying transport credential and
    /// socket first so subscription cleanup never writes frames to a live/blocking socket.
    pub fn expire_credentials(&mut self) {
        self.authenticated = false;
        self.credential = None;
        self.inner.revoke_connection();
        self.close_all_subscriptions();
    }

    /// Returns currently active tracked thread subscriptions (empty after credential expiry).
    pub fn tracked_threads(&self) -> &BTreeSet<String> {
        &self.tracked_threads
    }

    fn close_all_subscriptions(&mut self) {
        let ids: Vec<String> = std::mem::take(&mut self.tracked_threads)
            .into_iter()
            .collect();
        for tid in ids {
            let _ = self.inner.unsubscribe_thread(&tid);
        }
    }

    fn ensure_authenticated(&self) -> Result<(), EnvironmentError> {
        if self.authenticated && self.credential.is_some() {
            Ok(())
        } else {
            Err(EnvironmentError::Auth(format!(
                "Remote Environment `{}` credentials expired or missing. Local Environments remain available.",
                self.env_id
            )))
        }
    }

    fn sanitize_err(&mut self, err: EnvironmentError) -> EnvironmentError {
        let secret = self.credential.as_ref().map(SecretToken::expose);
        let classified = classify_remote_error(err, secret);
        if matches!(classified, EnvironmentError::Auth(_)) {
            self.expire_credentials();
        }
        classified
    }

    fn deny_write<T>(&self, operation: &str) -> Result<T, EnvironmentError> {
        match check_remote_writes_gate(&self.env_id, operation, REMOTE_WRITES_DEFAULT_OPT_IN) {
            Err(err) => Err(err),
            Ok(()) => Err(EnvironmentError::Unsupported(format!(
                "Remote Environment `{}` is read-only ({operation} is disabled — no local fallback).",
                self.env_id
            ))),
        }
    }
}

impl<E: Environment> Environment for ReadOnlyRemoteEnvironment<E> {
    fn id(&self) -> &str {
        &self.env_id
    }

    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.env_id.clone(),
            label: self.label.clone(),
            kind: EnvironmentKind::Remote,
            connected: self.authenticated && self.inner.summary().connected,
            ssh_host: self.ssh_host.clone(),
        }
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner.fetch_shell().map_err(|e| self.sanitize_err(e))
    }

    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner
            .fetch_thread(thread_id)
            .map_err(|e| self.sanitize_err(e))
    }

    fn pending_requests_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner
            .pending_requests_snapshot(thread_id)
            .map_err(|e| self.sanitize_err(e))
    }

    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner.list_models().map_err(|e| self.sanitize_err(e))
    }

    fn list_skills(
        &mut self,
        project_root: &str,
        provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner
            .list_skills(project_root, provider)
            .map_err(|e| self.sanitize_err(e))
    }

    fn list_branches(&mut self, project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner
            .list_branches(project_id)
            .map_err(|e| self.sanitize_err(e))
    }

    // --- Explicit read-only deny list (zero local fallback) ---

    fn add_project(&mut self, _path: &str) -> Result<ProjectRecord, EnvironmentError> {
        self.deny_write("add_project")
    }

    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        self.deny_write("create_thread")
    }

    fn create_side_chat(&mut self, _spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        self.deny_write("create_side_chat")
    }

    fn send_message(
        &mut self,
        _thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.deny_write("send_message")
    }

    fn send_message_with_id(
        &mut self,
        _thread_id: &str,
        _text: &str,
        _client_message_id: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.deny_write("send_message")
    }

    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("interrupt_turn")
    }

    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("respond_request")
    }

    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("set_model")
    }

    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("set_runtime_mode")
    }

    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("set_interaction_mode")
    }

    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
        self.deny_write("rename_thread")
    }

    fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        self.deny_write("archive_thread")
    }

    fn delete_thread(
        &mut self,
        _thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("delete_thread")
    }

    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("edit_queued_message")
    }

    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        self.deny_write("cancel_queued_message")
    }

    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        self.deny_write("resume_held_queue")
    }

    fn subscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.ensure_authenticated()?;
        self.inner
            .subscribe_thread(thread_id)
            .map_err(|e| self.sanitize_err(e))?;
        self.tracked_threads.insert(thread_id.to_owned());
        Ok(())
    }

    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.tracked_threads.remove(thread_id);
        self.inner
            .unsubscribe_thread(thread_id)
            .map_err(|e| self.sanitize_err(e))
    }

    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        if !self.authenticated {
            return Ok(Vec::new());
        }
        self.inner
            .poll_events(timeout)
            .map_err(|e| self.sanitize_err(e))
    }

    fn revoke_connection(&mut self) {
        self.expire_credentials();
    }
}
