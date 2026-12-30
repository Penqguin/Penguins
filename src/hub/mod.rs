//! Session-scoped Penguins Hub daemon and Unix domain socket client (ADR-0007).
//!
//! # Security & Naming Contract
//! - [`socket_path`] creates and verifies a user-owned, non-symlink `0700` runtime directory
//!   (`$XDG_RUNTIME_DIR/penguins` or `/tmp/penguins-<uid>/penguins`), hashing
//!   `(tmux_socket, session)` into a deterministic socket filename.
//! - [`SessionLock`] holds an exclusive OS advisory lock on a persistent sibling `.lock` file
//!   across stale-socket inspection, bind, serve, and unlink.
//! - The daemon checks endpoint ownership and inode identity before pathname operations. These
//!   checks and the operations are separate filesystem calls. They assume trusted parent
//!   directories with stable ancestry and cooperating processes.

pub mod client;
pub mod server;
pub mod transport;

pub const MAX_REQUEST_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_RESPONSE_FRAME_BYTES: usize = 16 * 1024 * 1024;

fn is_browse_pane(pane_id: &str) -> bool {
    pane_id == "browse" || pane_id.starts_with("browse-")
}

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for FileIdentity {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }
}

fn path_metadata(path: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("inspect Hub path `{}`: {error}", path.display())),
    }
}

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
/// The socket path must have trusted parent directories that stay stable while the lock is held.
pub fn acquire_session_lock(socket_path: &Path) -> Result<SessionLock, String> {
    acquire_session_lock_for_uid(socket_path, current_uid()?)
}

fn acquire_session_lock_for_uid(socket_path: &Path, uid: u32) -> Result<SessionLock, String> {
    let lock_path = socket_path.with_extension("lock");
    let open_error = |error| format!("open Hub lock file `{}`: {error}", lock_path.display());
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let expected = lock_identity(&lock_path, uid)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(open_error)?;
            if expected != FileIdentity::from(&file.metadata().map_err(open_error)?) {
                return Err(format!(
                    "Hub lock file `{}` changed during open.",
                    lock_path.display()
                ));
            }
            file
        }
        Err(error) => return Err(open_error(error)),
    };
    loop {
        match file.try_lock() {
            Ok(()) => break,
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
    let opened = FileIdentity::from(&file.metadata().map_err(open_error)?);
    if lock_identity(&lock_path, uid)? != opened {
        return Err(format!(
            "Hub lock file `{}` changed during lock acquisition.",
            lock_path.display()
        ));
    }
    Ok(SessionLock { _file: file })
}

fn lock_identity(path: &Path, uid: u32) -> Result<FileIdentity, String> {
    let meta = path_metadata(path)?
        .ok_or_else(|| format!("Hub lock file `{}` disappeared.", path.display()))?;
    if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 {
        return Err(format!(
            "Hub lock file `{}` must be a regular file owned by the current user with a single link.",
            path.display()
        ));
    }
    Ok(FileIdentity::from(&meta))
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
