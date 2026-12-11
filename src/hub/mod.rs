//! Session-scoped Penguins Hub daemon and Unix domain socket client (ADR-0007).
//!
//! # Security & Naming Contract
//! - [`socket_path`] creates and verifies a user-owned, non-symlink `0700` runtime directory
//!   (`$XDG_RUNTIME_DIR/penguins` or `/tmp/penguins-<uid>/penguins`), hashing
//!   `(tmux_socket, session)` into a deterministic socket filename.
//! - [`SessionLock`] acquires an exclusive OS advisory lock (`File::try_lock`) on a sibling
//!   `.lock` file across stale-socket inspection, bind, serve, and unlink so two Hubs never race.
//! - [`is_socket_file`] uses `symlink_metadata` so Penguins never unlinks a regular file,
//!   directory, or symlink when cleaning up a stale socket path.

pub mod client;
pub mod server;

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Exclusive per-socket advisory lock held for the lifetime of a running [`server::HubServer`].
///
/// The lock file inode is intentionally left in place on drop so ownership transfers atomically
/// via file-descriptor release without an unlink-and-recreate race between restarting Hubs.
pub struct SessionLock {
    _file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Acquires an exclusive non-blocking lock guarding `socket_path` against concurrent Hub startup.
pub fn acquire_session_lock(socket_path: &Path) -> Result<SessionLock, String> {
    let lock_path = socket_path.with_extension("lock");
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("open Hub lock file `{}`: {e}", lock_path.display()))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(SessionLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!(
                    "A Penguins Hub is already running for `{}`.",
                    socket_path.display()
                ));
            }
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Interrupted => {
                continue;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("lock Hub file `{}`: {e}", lock_path.display()));
            }
        }
    }
}

/// Returns `true` only if `path` exists as a Unix domain socket (never following symlinks).
#[cfg(unix)]
pub fn is_socket_file(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
pub fn is_socket_file(_path: &Path) -> bool {
    false
}

/// Derives and prepares the verified `0700` Unix domain socket path for `(tmux_socket, session)`.
pub fn socket_path(tmux_socket: Option<&str>, session: &str) -> Result<PathBuf, String> {
    let uid = current_uid()?;
    let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(xdg) => PathBuf::from(xdg),
        None => {
            let parent = PathBuf::from(format!("/tmp/penguins-{uid}"));
            ensure_private_dir(&parent, uid)?;
            parent
        }
    };
    let dir = base.join("penguins");
    ensure_private_dir(&dir, uid)?;

    let mut hasher = DefaultHasher::new();
    (tmux_socket.unwrap_or("default"), session).hash(&mut hasher);
    Ok(dir.join(format!("hub-{:016x}.sock", hasher.finish())))
}

#[cfg(unix)]
fn current_uid() -> Result<u32, String> {
    let output = std::process::Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("determine current user id: {e}"))?;
    if !output.status.success() {
        return Err("could not determine current user id".into());
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("parse user id: {e}"))
}

#[cfg(not(unix))]
fn current_uid() -> Result<u32, String> {
    Ok(0)
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path, expected_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "Hub runtime path `{}` must be a real directory, not a symlink or file.",
                    path.display()
                ));
            }
            if meta.uid() != expected_uid {
                return Err(format!(
                    "Hub runtime directory `{}` is not owned by the current user.",
                    path.display()
                ));
            }
            if meta.mode() & 0o077 != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("protect Hub directory `{}`: {e}", path.display()))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(path)
                .map_err(|e| format!("create Hub directory `{}`: {e}", path.display()))?;
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("verify Hub directory `{}`: {e}", path.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != expected_uid {
                return Err(format!(
                    "Hub runtime directory `{}` failed ownership verification.",
                    path.display()
                ));
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("protect Hub directory `{}`: {e}", path.display()))?;
            Ok(())
        }
        Err(err) => Err(format!("inspect Hub directory `{}`: {err}", path.display())),
    }
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path, _expected_uid: u32) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("create Hub directory: {e}"))
}

/// Probes whether a live Hub daemon is accepting connections on `path`.
#[cfg(unix)]
pub fn is_hub_running(path: &Path) -> bool {
    use std::os::unix::net::UnixStream;
    is_socket_file(path) && UnixStream::connect(path).is_ok()
}

#[cfg(not(unix))]
pub fn is_hub_running(_path: &Path) -> bool {
    false
}
