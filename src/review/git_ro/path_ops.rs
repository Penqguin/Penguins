//! Symlink-escape-proof relative path traversal, file reading, and submodule HEAD verification.
//!
//! Uses component-by-component `openat(..., O_NOFOLLOW | O_DIRECTORY)` on Unix so concurrent
//! directory-to-symlink swaps cannot escape the Thread's checkout root.

use super::super::hash::{Sha1, Sha256, encode_hex, git_blob_oid_hex, is_binary_bytes, sha256_hex};
use super::super::types::{
    CapturedContent, FileMode, FileVersionDigest, ReviewError, SnapshotLimits,
};
use super::batch::{CaptureBudgets, build_captured_content_with_budgets};
use super::parser::validate_oid;
use super::{FileStatFingerprint, MAX_BLOB_READ_BYTES, ReadOnlyGitContext, map_cli_err};
use crate::env::local_cli::desktop::git::push_safe_git_base_args;
use crate::env::local_cli::desktop::git_config::inspect_repo_path;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub(crate) enum WorkingFileOutcome {
    Missing,
    Directory,
    Captured {
        digest: FileVersionDigest,
        content: Option<CapturedContent>,
        stat: FileStatFingerprint,
        comparison_unavailable_reason: Option<String>,
    },
    Unavailable {
        reason: String,
    },
}

pub fn resolve_safe_rel_path(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return None;
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return None,
        }
    }
    Some(root.join(p))
}

fn rel_components(rel_path: &str) -> Result<Vec<&str>, ReviewError> {
    let err = |msg: &str| ReviewError::CheckoutUnavailable(format!("{msg} `{rel_path}`."));
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(err("Unsafe relative path"));
    }
    let p = Path::new(rel_path);
    if p.is_absolute() {
        return Err(err("Unsafe absolute path"));
    }
    let mut comps = Vec::new();
    for comp in p.components() {
        let Component::Normal(seg) = comp else {
            return Err(err("Unsafe path traversal in"));
        };
        comps.push(
            seg.to_str()
                .ok_or_else(|| err("Unsupported non-UTF-8 path component in"))?,
        );
    }
    if comps.is_empty() {
        return Err(err("Empty relative path"));
    }
    Ok(comps)
}

fn missing_stat() -> FileStatFingerprint {
    FileStatFingerprint {
        exists: false,
        len: 0,
        modified_nanos: None,
        is_symlink: false,
        is_executable: false,
    }
}

fn meta_modified_nanos(meta: &fs::Metadata) -> Option<u128> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

fn stat_from_meta(meta: &fs::Metadata, is_symlink: bool) -> FileStatFingerprint {
    FileStatFingerprint {
        exists: true,
        len: meta.len(),
        modified_nanos: meta_modified_nanos(meta),
        is_symlink,
        is_executable: !is_symlink && detect_file_mode(meta) == FileMode::Executable,
    }
}

fn detect_file_mode(meta: &fs::Metadata) -> FileMode {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            FileMode::Executable
        } else {
            FileMode::Regular
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        FileMode::Regular
    }
}

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    )
))]
mod safe_at {
    use super::*;
    use std::ffi::{CString, c_char, c_int};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const O_RDONLY: c_int = 0;

    #[cfg(target_os = "macos")]
    const O_NONBLOCK: c_int = 0x0000_0004;
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: c_int = 0x0000_0100;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: c_int = 0x0010_0000;
    #[cfg(target_os = "macos")]
    const O_SYMLINK: c_int = 0x0020_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: c_int = 0x0100_0000;
    #[cfg(target_os = "macos")]
    const ELOOP: c_int = 62;
    #[cfg(target_os = "macos")]
    const ENOENT: c_int = 2;
    #[cfg(target_os = "macos")]
    const ENOTDIR: c_int = 20;

    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_NONBLOCK: c_int = 0o4000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_DIRECTORY: c_int = 0o200000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_NOFOLLOW: c_int = 0o400000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_CLOEXEC: c_int = 0o2000000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_PATH: c_int = 0o10000000;

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_NONBLOCK: c_int = 0o4000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_DIRECTORY: c_int = 0o40000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_NOFOLLOW: c_int = 0o100000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_CLOEXEC: c_int = 0o2000000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_PATH: c_int = 0o10000000;

    #[cfg(target_os = "linux")]
    const ELOOP: c_int = 40;
    #[cfg(target_os = "linux")]
    const ENOENT: c_int = 2;
    #[cfg(target_os = "linux")]
    const ENOTDIR: c_int = 20;

    unsafe extern "C" {
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn readlinkat(
            dirfd: c_int,
            pathname: *const c_char,
            buf: *mut c_char,
            bufsiz: usize,
        ) -> isize;
    }

    fn cstr_from_str(s: &str) -> Result<CString, ReviewError> {
        CString::new(s).map_err(|_| ReviewError::CheckoutUnavailable("NUL byte in path.".into()))
    }

    fn open_root_dir(root: &Path) -> Result<OwnedFd, ReviewError> {
        let c_root = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| ReviewError::CheckoutUnavailable("Invalid checkout root path.".into()))?;
        let fd = unsafe { open(c_root.as_ptr(), O_RDONLY | O_DIRECTORY | O_CLOEXEC) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Cannot open checkout directory `{}`: {err}",
                root.display()
            )));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) enum LeafOpen {
        Missing,
        File(File),
        Symlink,
    }

    pub(super) fn open_dir_nofollow(
        root: &Path,
        dirs: &[&str],
        rel_path: &str,
    ) -> Result<Option<OwnedFd>, ReviewError> {
        let mut cur = open_root_dir(root)?;
        for &seg in dirs {
            let c_seg = cstr_from_str(seg)?;
            let fd = unsafe {
                openat(
                    cur.as_raw_fd(),
                    c_seg.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(ELOOP) => {
                        return Err(ReviewError::CheckoutUnavailable(format!(
                            "Refusing intermediate symlink escape at `{rel_path}`."
                        )));
                    }
                    Some(ENOTDIR) => {
                        // On macOS/BSD, O_DIRECTORY | O_NOFOLLOW on a symlink returns ENOTDIR.
                        let mut probe = [0 as c_char; 1];
                        let rl = unsafe {
                            readlinkat(cur.as_raw_fd(), c_seg.as_ptr(), probe.as_mut_ptr(), 1)
                        };
                        if rl >= 0 {
                            return Err(ReviewError::CheckoutUnavailable(format!(
                                "Refusing intermediate symlink escape at `{rel_path}`."
                            )));
                        }
                        return Ok(None);
                    }
                    Some(ENOENT) => return Ok(None),
                    _ => {
                        return Err(ReviewError::Io(format!(
                            "open directory component `{seg}` for `{rel_path}`: {err}"
                        )));
                    }
                }
            }
            cur = unsafe { OwnedFd::from_raw_fd(fd) };
        }
        Ok(Some(cur))
    }

    pub(super) fn open_leaf_nofollow(
        parent: &OwnedFd,
        leaf: &str,
        rel_path: &str,
    ) -> Result<LeafOpen, ReviewError> {
        let _ = rel_path;
        let c_leaf = cstr_from_str(leaf)?;
        let fd = unsafe {
            openat(
                parent.as_raw_fd(),
                c_leaf.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
            )
        };
        if fd >= 0 {
            return Ok(LeafOpen::File(unsafe { File::from_raw_fd(fd) }));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(ELOOP) => Ok(LeafOpen::Symlink),
            Some(ENOENT | ENOTDIR) => Ok(LeafOpen::Missing),
            _ => Err(ReviewError::Io(format!("open `{rel_path}`: {err}"))),
        }
    }

    pub(super) fn read_leaf_symlink_bytes(
        parent: &OwnedFd,
        leaf: &str,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, ReviewError> {
        let c_leaf = cstr_from_str(leaf)?;
        let mut cap = 1024usize;
        loop {
            let mut buf = vec![0u8; cap];
            let n = unsafe {
                readlinkat(
                    parent.as_raw_fd(),
                    c_leaf.as_ptr(),
                    buf.as_mut_ptr().cast::<c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ENOENT) {
                    return Ok(None);
                }
                return Err(ReviewError::Io(format!("read symlink `{rel_path}`: {err}")));
            }
            let n_usize = n as usize;
            if n_usize < buf.len() {
                buf.truncate(n_usize);
                return Ok(Some(buf));
            }
            if cap >= 64 * 1024 {
                return Err(ReviewError::Io(format!(
                    "Symlink target for `{rel_path}` exceeds 64 KiB."
                )));
            }
            cap *= 2;
        }
    }

    pub(super) fn stat_leaf_symlink(
        parent: &OwnedFd,
        leaf: &str,
        rel_path: &str,
    ) -> FileStatFingerprint {
        let Ok(c_leaf) = cstr_from_str(leaf) else {
            return missing_stat();
        };
        #[cfg(target_os = "macos")]
        let flags = O_SYMLINK | O_NOFOLLOW | O_CLOEXEC;
        #[cfg(target_os = "linux")]
        let flags = O_PATH | O_NOFOLLOW | O_CLOEXEC;
        let fd = unsafe { openat(parent.as_raw_fd(), c_leaf.as_ptr(), flags) };
        if fd >= 0 {
            let file = unsafe { File::from_raw_fd(fd) };
            if let Ok(meta) = file.metadata() {
                return stat_from_meta(&meta, true);
            }
        }
        match read_leaf_symlink_bytes(parent, leaf, rel_path) {
            Ok(Some(bytes)) => FileStatFingerprint {
                exists: true,
                len: bytes.len() as u64,
                modified_nanos: None,
                is_symlink: true,
                is_executable: false,
            },
            _ => missing_stat(),
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct FdIdentity {
        dev: u64,
        ino: u64,
        is_file: bool,
        len: u64,
        modified_nanos: Option<u128>,
    }

    fn fd_metadata(fd: &OwnedFd, label: &str) -> Result<fs::Metadata, ReviewError> {
        use std::mem::ManuallyDrop;
        let file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd.as_raw_fd()) });
        file.metadata()
            .map_err(|e| ReviewError::Io(format!("stat {label}: {e}")))
    }

    fn fd_identity(fd: &OwnedFd, label: &str) -> Result<FdIdentity, ReviewError> {
        use std::os::unix::fs::MetadataExt;
        let meta = fd_metadata(fd, label)?;
        Ok(FdIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            is_file: meta.is_file(),
            len: meta.len(),
            modified_nanos: meta_modified_nanos(&meta),
        })
    }

    fn open_dot_git_nofollow(
        dir_fd: &OwnedFd,
        rel_path: &str,
    ) -> Result<Option<OwnedFd>, ReviewError> {
        let c_git = CString::new(".git")
            .map_err(|_| ReviewError::CheckoutUnavailable("Invalid `.git` path.".into()))?;
        let fd = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_git.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
            )
        };
        if fd >= 0 {
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let meta = fd_metadata(&owned, &format!("`.git` in `{rel_path}`"))?;
            if !meta.is_dir() && !meta.is_file() {
                return Err(ReviewError::CheckoutUnavailable(format!(
                    "Unsupported `.git` entry type in submodule `{rel_path}`."
                )));
            }
            return Ok(Some(owned));
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(ELOOP) => Err(ReviewError::CheckoutUnavailable(format!(
                "Refusing symlinked `.git` in submodule `{rel_path}`."
            ))),
            Some(ENOENT | ENOTDIR) => Ok(None),
            _ => Err(ReviewError::Io(format!(
                "open `.git` in submodule `{rel_path}`: {}",
                io::Error::last_os_error()
            ))),
        }
    }

    fn concurrent_sub_err(rel_path: &str, detail: &str) -> ReviewError {
        ReviewError::CheckoutUnavailable(format!("Submodule `{rel_path}` {detail}."))
    }

    fn verify_anchored_submodule_unchanged(
        root: &Path,
        comps: &[&str],
        rel_path: &str,
        expected_sub: (u64, u64),
        expected_git: FdIdentity,
    ) -> Result<(), ReviewError> {
        let cur_sub = open_dir_nofollow(root, comps, rel_path)?
            .ok_or_else(|| concurrent_sub_err(rel_path, "was removed or replaced concurrently"))?;
        let sub_id = fd_identity(&cur_sub, "submodule directory")?;
        if (sub_id.dev, sub_id.ino) != expected_sub {
            return Err(concurrent_sub_err(
                rel_path,
                "was replaced concurrently during verification",
            ));
        }
        let cur_git = open_dot_git_nofollow(&cur_sub, rel_path)?
            .ok_or_else(|| concurrent_sub_err(rel_path, "`.git` was removed concurrently"))?;
        if fd_identity(&cur_git, "`.git` descriptor")? != expected_git {
            return Err(concurrent_sub_err(
                rel_path,
                "`.git` was replaced concurrently during verification",
            ));
        }
        Ok(())
    }

    pub(super) fn verify_submodule_head_anchored<F1, F2>(
        ctx: &ReadOnlyGitContext,
        comps: &[&str],
        rel_path: &str,
        before_inspect_hook: F1,
        before_command_hook: F2,
    ) -> Result<Result<crate::env::local_cli::desktop::git::SafeGitOutput, String>, ReviewError>
    where
        F1: FnOnce(&Path),
        F2: FnOnce(&Path),
    {
        use std::os::fd::AsFd;
        let Some(sub_fd) = open_dir_nofollow(&ctx.checkout_path, comps, rel_path)? else {
            return Ok(Err(format!(
                "Submodule `{rel_path}` is missing or not a directory; revision unavailable."
            )));
        };
        let Some(git_fd) = open_dot_git_nofollow(&sub_fd, rel_path)? else {
            return Ok(Err(format!(
                "Submodule `{rel_path}` is uninitialized; revision unavailable."
            )));
        };
        let sub_meta_id = fd_identity(&sub_fd, "submodule directory")?;
        let sub_id = (sub_meta_id.dev, sub_meta_id.ino);
        let git_id = fd_identity(&git_fd, "`.git` descriptor")?;
        drop(git_fd);
        let verify_unchanged = || {
            verify_anchored_submodule_unchanged(&ctx.checkout_path, comps, rel_path, sub_id, git_id)
        };

        before_inspect_hook(&ctx.checkout_path);
        let sub_canon = ensure_canonical_submodule(&ctx.checkout_path, rel_path)?;
        verify_unchanged()?;
        let inspected_res = inspect_repo_path(&sub_canon);
        verify_unchanged()?;
        let inspected = inspected_res.map_err(map_cli_err)?;

        before_command_hook(&ctx.checkout_path);
        let mut args = Vec::new();
        push_safe_git_base_args(&mut args, &inspected.overrides, ".");
        args.extend(["rev-parse", "--verify", "--quiet", "HEAD"].map(str::to_owned));
        let git_res = crate::env::local_cli::desktop::git::run_safe_git_raw_at(
            &sub_canon,
            sub_fd.as_fd(),
            None,
            &args,
            ctx.timeout,
            1024,
            false,
        );
        verify_unchanged()?;
        Ok(Ok(git_res.map_err(map_cli_err)?))
    }
}

impl ReadOnlyGitContext {
    pub fn stat_working_file(&self, rel_path: &str) -> FileStatFingerprint {
        match self.stat_working_file_checked(rel_path) {
            Ok(stat) => stat,
            Err(_) => FileStatFingerprint {
                exists: true,
                len: u64::MAX,
                modified_nanos: Some(u128::MAX),
                is_symlink: true,
                is_executable: false,
            },
        }
    }

    pub(crate) fn stat_working_file_checked(
        &self,
        rel_path: &str,
    ) -> Result<FileStatFingerprint, ReviewError> {
        let comps = rel_components(rel_path)?;
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        ))]
        {
            let (dirs, leaf) = (&comps[..comps.len() - 1], comps[comps.len() - 1]);
            let Some(parent_fd) = safe_at::open_dir_nofollow(&self.checkout_path, dirs, rel_path)?
            else {
                return Ok(missing_stat());
            };
            match safe_at::open_leaf_nofollow(&parent_fd, leaf, rel_path)? {
                safe_at::LeafOpen::Missing => Ok(missing_stat()),
                safe_at::LeafOpen::File(file) => {
                    let meta = file
                        .metadata()
                        .map_err(|e| ReviewError::Io(format!("stat `{rel_path}`: {e}")))?;
                    Ok(stat_from_meta(&meta, false))
                }
                safe_at::LeafOpen::Symlink => {
                    Ok(safe_at::stat_leaf_symlink(&parent_fd, leaf, rel_path))
                }
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        )))]
        {
            let Some(mut cur) = walk_dir_nofollow_fallback(
                &self.checkout_path,
                &comps[..comps.len() - 1],
                rel_path,
            )?
            else {
                return Ok(missing_stat());
            };
            cur.push(comps[comps.len() - 1]);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => Ok(stat_from_meta(&meta, meta.file_type().is_symlink())),
                Err(_) => Ok(missing_stat()),
            }
        }
    }

    pub(crate) fn read_working_file_with_budgets(
        &self,
        rel_path: &str,
        expected_mode: Option<FileMode>,
        limits: &SnapshotLimits,
        budgets: &mut CaptureBudgets,
    ) -> Result<WorkingFileOutcome, ReviewError> {
        let comps = rel_components(rel_path)?;
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        ))]
        {
            let (dirs, leaf) = (&comps[..comps.len() - 1], comps[comps.len() - 1]);
            let Some(parent_fd) = safe_at::open_dir_nofollow(&self.checkout_path, dirs, rel_path)?
            else {
                return Ok(WorkingFileOutcome::Missing);
            };
            match safe_at::open_leaf_nofollow(&parent_fd, leaf, rel_path)? {
                safe_at::LeafOpen::Missing => Ok(WorkingFileOutcome::Missing),
                safe_at::LeafOpen::Symlink => {
                    let Some(raw) = safe_at::read_leaf_symlink_bytes(&parent_fd, leaf, rel_path)?
                    else {
                        return Ok(WorkingFileOutcome::Missing);
                    };
                    let stat = safe_at::stat_leaf_symlink(&parent_fd, leaf, rel_path);
                    Ok(symlink_captured_outcome(&raw, stat, limits, budgets))
                }
                safe_at::LeafOpen::File(file) => {
                    read_regular_file(file, rel_path, expected_mode, limits, budgets)
                }
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        )))]
        {
            let Some(mut cur) = walk_dir_nofollow_fallback(
                &self.checkout_path,
                &comps[..comps.len() - 1],
                rel_path,
            )?
            else {
                return Ok(WorkingFileOutcome::Missing);
            };
            cur.push(comps[comps.len() - 1]);
            let meta = match fs::symlink_metadata(&cur) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(WorkingFileOutcome::Missing);
                }
                Err(e) => return Err(ReviewError::Io(format!("inspect `{rel_path}`: {e}"))),
            };
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&cur)
                    .map_err(|e| ReviewError::Io(format!("read symlink `{rel_path}`: {e}")))?;
                let raw = target.to_string_lossy().into_owned().into_bytes();
                return Ok(symlink_captured_outcome(
                    &raw,
                    stat_from_meta(&meta, true),
                    limits,
                    budgets,
                ));
            }
            if meta.is_dir() {
                return Ok(WorkingFileOutcome::Directory);
            }
            if !meta.is_file() {
                return Ok(WorkingFileOutcome::Unavailable {
                    reason: format!("Refusing non-regular file `{rel_path}`."),
                });
            }
            let file =
                File::open(&cur).map_err(|e| ReviewError::Io(format!("open `{rel_path}`: {e}")))?;
            read_regular_file(file, rel_path, expected_mode, limits, budgets)
        }
    }

    /// Verifies the actual checked-out `HEAD` commit OID of a submodule (`Gitlink`),
    /// refusing intermediate or leaf symlink escapes.
    pub(crate) fn verify_submodule_head(
        &self,
        rel_path: &str,
    ) -> Result<Result<String, String>, ReviewError> {
        self.verify_submodule_head_with_hooks(rel_path, |_| {}, |_| {})
    }

    #[doc(hidden)]
    pub fn verify_submodule_head_with_hooks<F1, F2>(
        &self,
        rel_path: &str,
        before_inspect_hook: F1,
        before_command_hook: F2,
    ) -> Result<Result<String, String>, ReviewError>
    where
        F1: FnOnce(&Path),
        F2: FnOnce(&Path),
    {
        let comps = rel_components(rel_path)?;
        let out = {
            #[cfg(any(
                target_os = "macos",
                all(
                    target_os = "linux",
                    any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
                )
            ))]
            {
                match safe_at::verify_submodule_head_anchored(
                    self,
                    &comps,
                    rel_path,
                    before_inspect_hook,
                    before_command_hook,
                )? {
                    Ok(out) => out,
                    Err(reason) => return Ok(Err(reason)),
                }
            }
            #[cfg(not(any(
                target_os = "macos",
                all(
                    target_os = "linux",
                    any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
                )
            )))]
            {
                let Some(cur) = walk_dir_nofollow_fallback(&self.checkout_path, &comps, rel_path)?
                else {
                    return Ok(Err(format!(
                        "Submodule `{rel_path}` is missing or not a directory; revision unavailable."
                    )));
                };
                if fs::symlink_metadata(cur.join(".git")).is_err() {
                    return Ok(Err(format!(
                        "Submodule `{rel_path}` is uninitialized; revision unavailable."
                    )));
                }
                before_inspect_hook(&self.checkout_path);
                let sub_canon = ensure_canonical_submodule(&self.checkout_path, rel_path)?;
                let sub_str = sub_canon.to_str().ok_or_else(|| {
                    ReviewError::CheckoutUnavailable("Submodule path not UTF-8.".into())
                })?;
                let inspected = inspect_repo_path(&sub_canon).map_err(map_cli_err)?;
                before_command_hook(&self.checkout_path);
                let _ = ensure_canonical_submodule(&self.checkout_path, rel_path)?;
                let mut args = Vec::new();
                push_safe_git_base_args(&mut args, &inspected.overrides, sub_str);
                args.extend(["rev-parse", "--verify", "--quiet", "HEAD"].map(str::to_owned));
                let res = crate::env::local_cli::desktop::git::run_safe_git_raw(
                    &sub_canon,
                    None,
                    &args,
                    self.timeout,
                    1024,
                    false,
                )
                .map_err(map_cli_err)?;
                let _ = ensure_canonical_submodule(&self.checkout_path, rel_path)?;
                res
            }
        };

        if !out.success {
            return Ok(Err(format!(
                "Submodule `{rel_path}` HEAD revision could not be resolved."
            )));
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if validate_oid(&oid).is_err() {
            return Ok(Err(format!(
                "Submodule `{rel_path}` returned invalid HEAD revision `{oid}`."
            )));
        }
        Ok(Ok(oid))
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    )
)))]
fn walk_dir_nofollow_fallback(
    root: &Path,
    dirs: &[&str],
    rel_path: &str,
) -> Result<Option<PathBuf>, ReviewError> {
    let mut cur = root.to_path_buf();
    for &seg in dirs {
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ReviewError::Io(format!("inspect `{rel_path}`: {e}"))),
        };
        if meta.file_type().is_symlink() {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Refusing intermediate symlink escape at `{rel_path}`."
            )));
        }
        if !meta.is_dir() {
            return Ok(None);
        }
    }
    Ok(Some(cur))
}

fn ensure_canonical_submodule(
    checkout_path: &Path,
    rel_path: &str,
) -> Result<PathBuf, ReviewError> {
    let sub_path = checkout_path.join(rel_path);
    let sub_canon = fs::canonicalize(&sub_path).map_err(|_| {
        ReviewError::CheckoutUnavailable(format!(
            "Refusing unreadable or escaped submodule `{rel_path}`."
        ))
    })?;
    if sub_canon != sub_path {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Refusing symlink escape at submodule `{rel_path}`."
        )));
    }
    Ok(sub_canon)
}

fn symlink_captured_outcome(
    raw: &[u8],
    stat: FileStatFingerprint,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> WorkingFileOutcome {
    let digest = FileVersionDigest {
        mode: FileMode::Symlink,
        byte_len: raw.len() as u64,
        sha256: sha256_hex(raw),
        git_blob_oid: git_blob_oid_hex(raw),
        is_binary: false,
    };
    let content = build_captured_content_with_budgets(
        FileMode::Symlink,
        raw,
        raw.len() as u64,
        false,
        limits,
        budgets,
    );
    WorkingFileOutcome::Captured {
        digest,
        content,
        stat,
        comparison_unavailable_reason: None,
    }
}

fn read_regular_file(
    mut file: File,
    rel_path: &str,
    expected_mode: Option<FileMode>,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> Result<WorkingFileOutcome, ReviewError> {
    let meta = file
        .metadata()
        .map_err(|e| ReviewError::Io(format!("stat `{rel_path}`: {e}")))?;
    if meta.is_dir() {
        return Ok(WorkingFileOutcome::Directory);
    }
    if !meta.is_file() {
        return Ok(WorkingFileOutcome::Unavailable {
            reason: format!("Refusing non-regular file `{rel_path}`."),
        });
    }

    let mode = expected_mode.unwrap_or_else(|| detect_file_mode(&meta));
    let byte_len = meta.len();
    let hash_cap = MAX_BLOB_READ_BYTES as u64;
    let preview_cap = limits
        .max_preview_bytes
        .min(budgets.remaining_preview_bytes);
    let capture_cap = if budgets.remaining_inline_bytes > 0 {
        limits
            .max_file_content_bytes
            .min(budgets.remaining_inline_bytes)
            .max(preview_cap)
            .max(8_192)
    } else {
        preview_cap.max(8_192)
    };

    if byte_len > hash_cap {
        let mut sample = Vec::new();
        let mut buf = [0u8; 8192];
        while sample.len() < capture_cap {
            let take = (capture_cap - sample.len()).min(buf.len());
            let n = file
                .read(&mut buf[..take])
                .map_err(|e| ReviewError::Io(format!("read `{rel_path}`: {e}")))?;
            if n == 0 {
                break;
            }
            sample.extend_from_slice(&buf[..n]);
        }
        return Ok(oversized_working_outcome(
            mode,
            &sample,
            byte_len,
            stat_from_meta(&meta, false),
            limits,
            budgets,
            format!(
                "File `{rel_path}` exceeds maximum hashable size ({byte_len} bytes); comparison is incomplete."
            ),
        ));
    }

    let stat = stat_from_meta(&meta, false);
    let mut sha256_hasher = Sha256::new();
    let mut sha1_hasher = Sha1::new();
    sha1_hasher.update(format!("blob {byte_len}\0").as_bytes());
    let mut sample = Vec::new();
    let mut total_read = 0u64;
    let mut buf = [0u8; 8192];

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| ReviewError::Io(format!("read `{rel_path}`: {e}")))?;
        if n == 0 {
            break;
        }
        total_read += n as u64;
        if total_read > hash_cap {
            return Ok(oversized_working_outcome(
                mode,
                &sample,
                total_read,
                FileStatFingerprint {
                    len: total_read,
                    ..stat
                },
                limits,
                budgets,
                format!(
                    "File `{rel_path}` grew beyond maximum hashable size during read; comparison is incomplete."
                ),
            ));
        }
        let chunk = &buf[..n];
        sha256_hasher.update(chunk);
        sha1_hasher.update(chunk);
        if sample.len() < capture_cap {
            let take = (capture_cap - sample.len()).min(n);
            sample.extend_from_slice(&chunk[..take]);
        }
    }

    if total_read != byte_len {
        return Ok(WorkingFileOutcome::Unavailable {
            reason: format!(
                "File `{rel_path}` changed size during read ({byte_len} -> {total_read} bytes)."
            ),
        });
    }

    let is_binary = is_binary_bytes(&sample);
    let digest = FileVersionDigest {
        mode,
        byte_len,
        sha256: encode_hex(&sha256_hasher.finalize()),
        git_blob_oid: encode_hex(&sha1_hasher.finalize()),
        is_binary,
    };
    let content =
        build_captured_content_with_budgets(mode, &sample, byte_len, is_binary, limits, budgets);
    Ok(WorkingFileOutcome::Captured {
        digest,
        content,
        stat,
        comparison_unavailable_reason: None,
    })
}

fn oversized_working_outcome(
    mode: FileMode,
    sample: &[u8],
    byte_len: u64,
    stat: FileStatFingerprint,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
    reason: String,
) -> WorkingFileOutcome {
    let is_binary = is_binary_bytes(sample);
    let digest = FileVersionDigest {
        mode,
        byte_len,
        sha256: String::new(),
        git_blob_oid: String::new(),
        is_binary,
    };
    let content =
        build_captured_content_with_budgets(mode, sample, byte_len, is_binary, limits, budgets);
    WorkingFileOutcome::Captured {
        digest,
        content,
        stat,
        comparison_unavailable_reason: Some(reason),
    }
}
