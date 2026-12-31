#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    )
))]
pub(in crate::review::fs_util) mod unix_impl {
    use super::super::*;
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    pub(in crate::review::fs_util) type DirHandle = OwnedFd;

    const O_RDONLY: c_int = 0;
    const O_WRONLY: c_int = 1;
    const O_RDWR: c_int = 2;

    #[cfg(target_os = "macos")]
    type ModeT = u16;
    #[cfg(target_os = "linux")]
    type ModeT = u32;

    #[cfg(target_os = "macos")]
    const O_NONBLOCK: c_int = 0x0000_0004;
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: c_int = 0x0000_0100;
    #[cfg(target_os = "macos")]
    const O_CREAT: c_int = 0x0000_0200;
    #[cfg(target_os = "macos")]
    const O_EXCL: c_int = 0x0000_0800;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: c_int = 0x0010_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: c_int = 0x0100_0000;
    #[cfg(target_os = "macos")]
    const AT_REMOVEDIR: c_int = 0x0080;
    #[cfg(target_os = "macos")]
    const ENOENT: c_int = 2;
    #[cfg(target_os = "macos")]
    const EEXIST: c_int = 17;
    #[cfg(target_os = "macos")]
    const ENOTDIR: c_int = 20;
    #[cfg(target_os = "macos")]
    const ELOOP: c_int = 62;

    #[cfg(target_os = "linux")]
    const O_NONBLOCK: c_int = 0o4000;
    #[cfg(target_os = "linux")]
    const O_CREAT: c_int = 0o100;
    #[cfg(target_os = "linux")]
    const O_EXCL: c_int = 0o200;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: c_int = 0o2000000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_DIRECTORY: c_int = 0o200000;
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    const O_NOFOLLOW: c_int = 0o400000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_DIRECTORY: c_int = 0o40000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_NOFOLLOW: c_int = 0o100000;
    #[cfg(target_os = "linux")]
    const AT_REMOVEDIR: c_int = 0x0200;
    #[cfg(target_os = "linux")]
    const ENOENT: c_int = 2;
    #[cfg(target_os = "linux")]
    const EEXIST: c_int = 17;
    #[cfg(target_os = "linux")]
    const ENOTDIR: c_int = 20;
    #[cfg(target_os = "linux")]
    const ELOOP: c_int = 40;

    unsafe extern "C" {
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn mkdirat(dirfd: c_int, pathname: *const c_char, mode: ModeT) -> c_int;
        fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        fn unlinkat(dirfd: c_int, pathname: *const c_char, flags: c_int) -> c_int;
        fn readlinkat(
            dirfd: c_int,
            pathname: *const c_char,
            buf: *mut c_char,
            bufsiz: usize,
        ) -> isize;
    }

    fn cstr(s: &OsStr) -> Result<CString, ReviewError> {
        CString::new(s.as_bytes())
            .map_err(|_| ReviewError::Io("NUL byte in review storage path.".into()))
    }

    fn is_symlink_in_dir(parent: &OwnedFd, c_name: &CString) -> bool {
        let mut probe = [0 as c_char; 1];
        let n = unsafe { readlinkat(parent.as_raw_fd(), c_name.as_ptr(), probe.as_mut_ptr(), 1) };
        n >= 0
    }

    fn ensure_dir_fd_private(fd: OwnedFd, path: &Path) -> Result<OwnedFd, ReviewError> {
        let file = File::from(fd);
        let meta = file.metadata().map_err(|e| {
            ReviewError::Io(format!(
                "Failed inspecting review directory `{}`: {e}",
                path.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(ReviewError::Io(format!(
                "Expected review directory at `{}`.",
                path.display()
            )));
        }
        if (meta.permissions().mode() & 0o777) != 0o700 {
            file.set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(|e| {
                    ReviewError::Io(format!(
                        "Failed securing review directory `{}`: {e}",
                        path.display()
                    ))
                })?;
        }
        Ok(OwnedFd::from(file))
    }

    fn ensure_file_fd_private(file: File, path: &Path) -> Result<File, ReviewError> {
        let meta = file.metadata().map_err(|e| {
            ReviewError::Io(format!(
                "Failed inspecting review file `{}`: {e}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(ReviewError::Io(format!(
                "Expected regular review file at `{}`.",
                path.display()
            )));
        }
        if (meta.permissions().mode() & 0o777) != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    ReviewError::Io(format!(
                        "Failed securing review file `{}`: {e}",
                        path.display()
                    ))
                })?;
        }
        Ok(file)
    }

    pub(in crate::review::fs_util) fn open_dir_allow_ancestor_symlinks(
        path: &Path,
    ) -> Result<OwnedFd, ReviewError> {
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let c_path = cstr(target.as_os_str())?;
        let fd = unsafe { open(c_path.as_ptr(), O_RDONLY | O_DIRECTORY | O_CLOEXEC) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(ReviewError::Io(format!(
                "Failed opening review directory `{}`: {err}",
                target.display()
            )));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(in crate::review::fs_util) fn open_existing_dir_allow_ancestor_symlinks(
        path: &Path,
    ) -> Result<Option<OwnedFd>, ReviewError> {
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let c_path = cstr(target.as_os_str())?;
        let fd = unsafe { open(c_path.as_ptr(), O_RDONLY | O_DIRECTORY | O_CLOEXEC) };
        if fd >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ENOENT) {
            return Ok(None);
        }
        Err(ReviewError::Io(format!(
            "Failed opening review directory `{}`: {err}",
            target.display()
        )))
    }

    pub(in crate::review::fs_util) fn open_dir_nofollow_abs(
        path: &Path,
    ) -> Result<OwnedFd, ReviewError> {
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let c_path = cstr(target.as_os_str())?;
        let fd = unsafe {
            open(
                c_path.as_ptr(),
                O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
            )
        };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(ELOOP) => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                target.display()
            ))),
            Some(ENOTDIR)
                if fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) =>
            {
                Err(ReviewError::Io(format!(
                    "Refusing symlinked review storage directory `{}`.",
                    target.display()
                )))
            }
            _ => Err(ReviewError::Io(format!(
                "Failed opening review storage directory `{}`: {err}",
                target.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn open_child_dir_nofollow(
        parent: &OwnedFd,
        name: &OsStr,
        display: &Path,
    ) -> Result<Option<OwnedFd>, ReviewError> {
        let c_name = cstr(name)?;
        let fd = unsafe {
            openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
            )
        };
        if fd >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(ENOENT) => Ok(None),
            Some(ELOOP) => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                display.display()
            ))),
            Some(ENOTDIR) if is_symlink_in_dir(parent, &c_name) => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                display.display()
            ))),
            Some(ENOTDIR) => Err(ReviewError::Io(format!(
                "Expected review storage directory at `{}`.",
                display.display()
            ))),
            _ => Err(ReviewError::Io(format!(
                "Failed opening review storage directory `{}`: {err}",
                display.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn ensure_child_dir_nofollow(
        parent: &OwnedFd,
        name: &OsStr,
        display: &Path,
    ) -> Result<OwnedFd, ReviewError> {
        if let Some(existing) = open_child_dir_nofollow(parent, name, display)? {
            return ensure_dir_fd_private(existing, display);
        }
        let c_name = cstr(name)?;
        let rc = unsafe { mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700 as ModeT) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(EEXIST) {
                return Err(ReviewError::Io(format!(
                    "Failed creating review state directory `{}`: {err}",
                    display.display()
                )));
            }
        }
        let fd = open_child_dir_nofollow(parent, name, display)?.ok_or_else(|| {
            ReviewError::Io(format!(
                "Review state directory `{}` vanished after creation.",
                display.display()
            ))
        })?;
        ensure_dir_fd_private(fd, display)
    }

    pub(in crate::review::fs_util) fn ensure_private_dir_preserving_ancestors(
        dir: &Path,
    ) -> Result<OwnedFd, ReviewError> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ReviewError::Io(format!(
                        "Refusing symlinked review storage directory `{}`.",
                        dir.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(ReviewError::Io(format!(
                        "Expected review storage directory at `{}`.",
                        dir.display()
                    )));
                }
                let fd = open_dir_nofollow_abs(dir)?;
                return ensure_dir_fd_private(fd, dir);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ReviewError::Io(format!(
                    "Failed inspecting review directory `{}`: {e}",
                    dir.display()
                )));
            }
        }

        let mut missing = Vec::new();
        let mut cur = dir;
        let anchor = loop {
            match fs::symlink_metadata(cur) {
                Ok(_) => break cur,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Some(name) = cur.file_name() else {
                        break Path::new(".");
                    };
                    missing.push(name.to_os_string());
                    match cur.parent() {
                        Some(p) if !p.as_os_str().is_empty() => cur = p,
                        _ => break Path::new("."),
                    }
                }
                Err(e) => {
                    return Err(ReviewError::Io(format!(
                        "Failed inspecting review directory `{}`: {e}",
                        cur.display()
                    )));
                }
            }
        };

        if super::super::is_protected_storage_subdir_name(anchor.file_name())
            && fs::symlink_metadata(anchor).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                anchor.display()
            )));
        }

        let mut cur_fd = open_dir_allow_ancestor_symlinks(anchor)?;
        let mut cur_path = anchor.to_path_buf();
        for seg in missing.into_iter().rev() {
            cur_path.push(&seg);
            cur_fd = ensure_child_dir_nofollow(&cur_fd, &seg, &cur_path)?;
        }
        Ok(cur_fd)
    }

    pub(in crate::review::fs_util) fn open_existing_regular_nofollow(
        parent: &OwnedFd,
        name: &OsStr,
        display: &Path,
    ) -> Result<Option<File>, ReviewError> {
        let c_name = cstr(name)?;
        let fd = unsafe {
            openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
            )
        };
        if fd >= 0 {
            let file = unsafe { File::from_raw_fd(fd) };
            let meta = file.metadata().map_err(|e| {
                ReviewError::Io(format!(
                    "Failed inspecting review file `{}`: {e}",
                    display.display()
                ))
            })?;
            if !meta.is_file() {
                return Err(ReviewError::Io(format!(
                    "Expected regular review file at `{}`.",
                    display.display()
                )));
            }
            return Ok(Some(file));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(ENOENT) => Ok(None),
            Some(ELOOP) => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage file `{}`.",
                display.display()
            ))),
            _ => Err(ReviewError::Io(format!(
                "Failed opening review file `{}`: {err}",
                display.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn ensure_leaf_not_symlink(
        parent: &OwnedFd,
        name: &OsStr,
        display: &Path,
    ) -> Result<(), ReviewError> {
        let _ = open_existing_regular_nofollow(parent, name, display)?;
        Ok(())
    }

    pub(in crate::review::fs_util) fn open_rw_lock_nofollow(
        parent: &OwnedFd,
        lock_name: &OsStr,
        display: &Path,
    ) -> Result<File, ReviewError> {
        let c_name = cstr(lock_name)?;
        let fd = unsafe {
            openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC,
                0o600 as c_uint,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ELOOP) {
                return Err(ReviewError::Io(format!(
                    "Refusing symlinked review lock `{}`.",
                    display.display()
                )));
            }
            return Err(ReviewError::Io(format!(
                "Failed opening review lock `{}`: {err}",
                display.display()
            )));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        ensure_file_fd_private(file, display)
    }

    pub(in crate::review::fs_util) fn create_exclusive_temp_nofollow(
        parent: &OwnedFd,
        tmp_name: &OsStr,
        display: &Path,
    ) -> io::Result<File> {
        let c_name = CString::new(tmp_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in temp filename"))?;
        let fd = unsafe {
            openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                0o600 as c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if let Ok(meta) = file.metadata()
            && (meta.permissions().mode() & 0o777) != 0o600
        {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let _ = display;
        Ok(file)
    }

    pub(in crate::review::fs_util) fn rename_in_dir(
        parent: &OwnedFd,
        old_name: &OsStr,
        new_name: &OsStr,
    ) -> io::Result<()> {
        let c_old = CString::new(old_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))?;
        let c_new = CString::new(new_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))?;
        let rc = unsafe {
            renameat(
                parent.as_raw_fd(),
                c_old.as_ptr(),
                parent.as_raw_fd(),
                c_new.as_ptr(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(in crate::review::fs_util) fn unlink_in_dir(
        parent: &OwnedFd,
        name: &OsStr,
        remove_dir: bool,
    ) -> io::Result<()> {
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))?;
        let flags = if remove_dir { AT_REMOVEDIR } else { 0 };
        let rc = unsafe { unlinkat(parent.as_raw_fd(), c_name.as_ptr(), flags) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(in crate::review::fs_util) fn read_dir_verified(
        dir_fd: &OwnedFd,
        dir_path: &Path,
    ) -> Result<Vec<PrivateDirEntry>, ReviewError> {
        let fd_file = dir_fd.try_clone().map_err(|e| {
            ReviewError::Io(format!(
                "Failed cloning directory descriptor for `{}`: {e}",
                dir_path.display()
            ))
        })?;
        let fd_meta = File::from(fd_file).metadata().map_err(|e| {
            ReviewError::Io(format!(
                "Failed inspecting review directory `{}`: {e}",
                dir_path.display()
            ))
        })?;
        let path_meta = fs::symlink_metadata(dir_path).map_err(|e| {
            ReviewError::Io(format!(
                "Failed inspecting review directory `{}`: {e}",
                dir_path.display()
            ))
        })?;
        if path_meta.file_type().is_symlink()
            || !path_meta.is_dir()
            || path_meta.dev() != fd_meta.dev()
            || path_meta.ino() != fd_meta.ino()
        {
            return Err(ReviewError::Io(format!(
                "Refusing symlinked or concurrently swapped review directory `{}`.",
                dir_path.display()
            )));
        }

        let entries = fs::read_dir(dir_path).map_err(|e| {
            ReviewError::Io(format!(
                "Failed scanning review directory `{}`: {e}",
                dir_path.display()
            ))
        })?;
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| {
                ReviewError::Io(format!(
                    "Failed reading entry in `{}`: {e}",
                    dir_path.display()
                ))
            })?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let kind = classify_entry_in_dir(dir_fd, OsStr::new(&name));
            out.push(PrivateDirEntry { name, kind });
        }
        Ok(out)
    }

    fn classify_entry_in_dir(dir_fd: &OwnedFd, name: &OsStr) -> PrivateEntryKind {
        let Ok(c_name) = CString::new(name.as_bytes()) else {
            return PrivateEntryKind::Other;
        };
        if is_symlink_in_dir(dir_fd, &c_name) {
            return PrivateEntryKind::Symlink;
        }
        let dir_probe = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
            )
        };
        if dir_probe >= 0 {
            let _ = unsafe { OwnedFd::from_raw_fd(dir_probe) };
            return PrivateEntryKind::Directory;
        }
        let file_probe = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
            )
        };
        if file_probe >= 0 {
            let file = unsafe { File::from_raw_fd(file_probe) };
            if file.metadata().is_ok_and(|m| m.is_file()) {
                return PrivateEntryKind::RegularFile;
            }
        }
        PrivateEntryKind::Other
    }
}

pub(in crate::review::fs_util) use unix_impl::*;

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    )
)))]
pub(in crate::review::fs_util) mod fallback_impl {
    use super::super::*;
    use std::fs::OpenOptions;
    use std::io;

    pub(in crate::review::fs_util) type DirHandle = PathBuf;

    fn reject_symlink(path: &Path) -> Result<(), ReviewError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage path `{}`.",
                path.display()
            ))),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(ReviewError::Io(format!(
                "Failed inspecting review path `{}`: {e}",
                path.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn open_dir_allow_ancestor_symlinks(
        path: &Path,
    ) -> Result<PathBuf, ReviewError> {
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let meta = fs::metadata(target).map_err(|e| {
            ReviewError::Io(format!(
                "Failed opening review directory `{}`: {e}",
                target.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(ReviewError::Io(format!(
                "Expected review directory at `{}`.",
                target.display()
            )));
        }
        Ok(target.to_path_buf())
    }

    pub(in crate::review::fs_util) fn open_existing_dir_allow_ancestor_symlinks(
        path: &Path,
    ) -> Result<Option<PathBuf>, ReviewError> {
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        match fs::metadata(target) {
            Ok(meta) if meta.is_dir() => Ok(Some(target.to_path_buf())),
            Ok(_) => Err(ReviewError::Io(format!(
                "Expected review directory at `{}`.",
                target.display()
            ))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReviewError::Io(format!(
                "Failed opening review directory `{}`: {e}",
                target.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn open_dir_nofollow_abs(
        path: &Path,
    ) -> Result<PathBuf, ReviewError> {
        reject_symlink(path)?;
        open_dir_allow_ancestor_symlinks(path)
    }

    pub(in crate::review::fs_util) fn open_child_dir_nofollow(
        parent: &PathBuf,
        name: &OsStr,
        display: &Path,
    ) -> Result<Option<PathBuf>, ReviewError> {
        let child = parent.join(name);
        match fs::symlink_metadata(&child) {
            Ok(meta) if meta.file_type().is_symlink() => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                display.display()
            ))),
            Ok(meta) if meta.is_dir() => Ok(Some(child)),
            Ok(_) => Err(ReviewError::Io(format!(
                "Expected review storage directory at `{}`.",
                display.display()
            ))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReviewError::Io(format!(
                "Failed opening review directory `{}`: {e}",
                display.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn ensure_child_dir_nofollow(
        parent: &PathBuf,
        name: &OsStr,
        display: &Path,
    ) -> Result<PathBuf, ReviewError> {
        if let Some(existing) = open_child_dir_nofollow(parent, name, display)? {
            return Ok(existing);
        }
        let child = parent.join(name);
        fs::DirBuilder::new()
            .recursive(false)
            .create(&child)
            .or_else(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(ReviewError::Io(format!(
                        "Failed creating review state directory `{}`: {e}",
                        display.display()
                    )))
                }
            })?;
        open_child_dir_nofollow(parent, name, display)?.ok_or_else(|| {
            ReviewError::Io(format!(
                "Review state directory `{}` vanished after creation.",
                display.display()
            ))
        })
    }

    pub(in crate::review::fs_util) fn ensure_private_dir_preserving_ancestors(
        dir: &Path,
    ) -> Result<PathBuf, ReviewError> {
        reject_symlink(dir)?;
        let mut missing = Vec::new();
        let mut cur = dir;
        let anchor = loop {
            match fs::symlink_metadata(cur) {
                Ok(_) => break cur,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Some(name) = cur.file_name() else {
                        break Path::new(".");
                    };
                    missing.push(name.to_os_string());
                    match cur.parent() {
                        Some(p) if !p.as_os_str().is_empty() => cur = p,
                        _ => break Path::new("."),
                    }
                }
                Err(e) => {
                    return Err(ReviewError::Io(format!(
                        "Failed inspecting review directory `{}`: {e}",
                        cur.display()
                    )));
                }
            }
        };
        if super::super::is_protected_storage_subdir_name(anchor.file_name())
            && fs::symlink_metadata(anchor).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(ReviewError::Io(format!(
                "Refusing symlinked review storage directory `{}`.",
                anchor.display()
            )));
        }
        let mut cur_dir = open_dir_allow_ancestor_symlinks(anchor)?;
        let mut cur_path = anchor.to_path_buf();
        for seg in missing.into_iter().rev() {
            cur_path.push(&seg);
            cur_dir = ensure_child_dir_nofollow(&cur_dir, &seg, &cur_path)?;
        }
        Ok(cur_dir)
    }

    pub(in crate::review::fs_util) fn open_existing_regular_nofollow(
        parent: &PathBuf,
        name: &OsStr,
        display: &Path,
    ) -> Result<Option<File>, ReviewError> {
        let target = parent.join(name);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => Err(ReviewError::Io(format!(
                "Refusing symlinked review storage file `{}`.",
                display.display()
            ))),
            Ok(meta) if meta.is_file() => File::open(&target).map(Some).map_err(|e| {
                ReviewError::Io(format!(
                    "Failed opening review file `{}`: {e}",
                    display.display()
                ))
            }),
            Ok(_) => Err(ReviewError::Io(format!(
                "Expected regular review file at `{}`.",
                display.display()
            ))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReviewError::Io(format!(
                "Failed inspecting review file `{}`: {e}",
                display.display()
            ))),
        }
    }

    pub(in crate::review::fs_util) fn ensure_leaf_not_symlink(
        parent: &PathBuf,
        name: &OsStr,
        display: &Path,
    ) -> Result<(), ReviewError> {
        let _ = open_existing_regular_nofollow(parent, name, display)?;
        Ok(())
    }

    pub(in crate::review::fs_util) fn open_rw_lock_nofollow(
        parent: &PathBuf,
        lock_name: &OsStr,
        display: &Path,
    ) -> Result<File, ReviewError> {
        let target = parent.join(lock_name);
        reject_symlink(&target)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&target)
            .map_err(|e| {
                ReviewError::Io(format!(
                    "Failed opening review lock `{}`: {e}",
                    display.display()
                ))
            })
    }

    pub(in crate::review::fs_util) fn create_exclusive_temp_nofollow(
        parent: &PathBuf,
        tmp_name: &OsStr,
        _display: &Path,
    ) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(parent.join(tmp_name))
    }

    pub(in crate::review::fs_util) fn rename_in_dir(
        parent: &PathBuf,
        old_name: &OsStr,
        new_name: &OsStr,
    ) -> io::Result<()> {
        fs::rename(parent.join(old_name), parent.join(new_name))
    }

    pub(in crate::review::fs_util) fn unlink_in_dir(
        parent: &PathBuf,
        name: &OsStr,
        remove_dir: bool,
    ) -> io::Result<()> {
        let target = parent.join(name);
        if remove_dir {
            fs::remove_dir(target)
        } else {
            fs::remove_file(target)
        }
    }

    pub(in crate::review::fs_util) fn read_dir_verified(
        dir: &PathBuf,
        dir_path: &Path,
    ) -> Result<Vec<PrivateDirEntry>, ReviewError> {
        reject_symlink(dir)?;
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| {
            ReviewError::Io(format!(
                "Failed scanning review directory `{}`: {e}",
                dir_path.display()
            ))
        })? {
            let entry = entry.map_err(|e| ReviewError::Io(e.to_string()))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let kind = match fs::symlink_metadata(entry.path()) {
                Ok(m) if m.file_type().is_symlink() => PrivateEntryKind::Symlink,
                Ok(m) if m.is_dir() => PrivateEntryKind::Directory,
                Ok(m) if m.is_file() => PrivateEntryKind::RegularFile,
                _ => PrivateEntryKind::Other,
            };
            out.push(PrivateDirEntry { name, kind });
        }
        Ok(out)
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    )
)))]
pub(in crate::review::fs_util) use fallback_impl::*;
