//! Deadline-bound subprocess output collection.
use super::super::{LocalCliConfig, LocalCliError};
use crate::t3_cli;
use std::io::{self, ErrorKind, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(in crate::env::local_cli) struct BoundedOutput {
    pub(in crate::env::local_cli) status: ExitStatus,
    pub(in crate::env::local_cli) stdout: Vec<u8>,
    pub(in crate::env::local_cli) stderr: Vec<u8>,
}

pub(in crate::env::local_cli) fn run_bounded(
    binary: &Path,
    base_args: &[String],
    config: &LocalCliConfig,
    include_base_dir: bool,
    cwd: Option<&Path>,
    is_mutating: bool,
) -> Result<BoundedOutput, LocalCliError> {
    let current_pid = std::process::id();
    t3_cli::check_forward_guard(
        std::env::var_os(t3_cli::FORWARD_GUARD_ENV).as_deref(),
        current_pid,
        t3_cli::current_parent_pid(),
        t3_cli::is_process_shell_interpreter,
    )
    .map_err(|reason| LocalCliError::RecursionGuard { reason })?;

    let mut args = base_args.to_vec();
    if include_base_dir && let Some(ref base_dir) = config.base_dir {
        args.push("--base-dir".to_owned());
        args.push(base_dir.display().to_string());
    }

    let next_guard = t3_cli::format_forward_guard(current_pid, t3_cli::is_wrapper_script(binary));
    let mut cmd = Command::new(binary);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env(t3_cli::FORWARD_GUARD_ENV, next_guard)
        .env_remove(t3_cli::RECURSION_GUARD_ENV);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            LocalCliError::Unsupported {
                reason: "The T3 Code CLI (`t3`) was not found on PATH.".into(),
            }
        } else {
            LocalCliError::Io {
                reason: format!("Failed to launch `{}`: {err}", binary.display()),
            }
        }
    })?;
    let limit = config.max_output_bytes;
    let deadline = Instant::now() + config.timeout;

    #[cfg(unix)]
    {
        collect_child_output_unix(&mut child, deadline, config.timeout, limit, is_mutating)
    }
    #[cfg(not(unix))]
    {
        collect_child_output_fallback(&mut child, deadline, config.timeout, limit, is_mutating)
    }
}

#[cfg(windows)]
pub(in crate::env::local_cli) fn pipe_available(
    handle: std::os::windows::io::RawHandle,
) -> io::Result<Option<usize>> {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            buffer: *mut c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    let ok = unsafe {
        PeekNamedPipe(
            handle,
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(109) {
            Ok(None)
        } else {
            Err(err)
        };
    }
    Ok(Some(available as usize))
}

#[cfg(unix)]
pub(in crate::env::local_cli) fn set_pipe_nonblocking(fd: std::os::fd::RawFd) -> io::Result<()> {
    unix_io::set_nonblocking(fd)
}

#[cfg(unix)]
mod unix_io {
    use std::ffi::{c_int, c_short};
    use std::io;
    use std::os::fd::RawFd;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    pub(super) type Nfds = std::ffi::c_uint;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    pub(super) type Nfds = std::ffi::c_ulong;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const O_NONBLOCK: c_int = 0x0004;
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: c_int = 0x0800;

    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;
    const SIGKILL: c_int = 9;
    pub(super) const POLLIN: c_short = 0x0001;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct PollFd {
        pub(super) fd: c_int,
        pub(super) events: c_short,
        pub(super) revents: c_short,
    }

    unsafe extern "C" {
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
        fn kill(pid: c_int, sig: c_int) -> c_int;
    }

    pub(super) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
        let flags = unsafe { fcntl(fd, F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn poll_fds(fds: &mut [PollFd], timeout_ms: c_int) -> io::Result<c_int> {
        let ret = unsafe { poll(fds.as_mut_ptr(), fds.len() as Nfds, timeout_ms) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ret)
    }

    pub(super) fn kill_pg(pid: u32) {
        if let Ok(pgid) = c_int::try_from(pid)
            && pgid > 0
        {
            let _ = unsafe { kill(-pgid, SIGKILL) };
        }
    }
}

#[cfg(unix)]
enum DrainOutcome {
    WouldBlock,
    Eof,
    TooLarge,
    Timeout,
    Error(io::Error),
}

#[cfg(unix)]
fn drain_nonblocking_pipe(
    pipe: &mut impl Read,
    buf: &mut Vec<u8>,
    limit: usize,
    deadline: Instant,
) -> DrainOutcome {
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return DrainOutcome::Timeout;
        }
        let max_read = limit
            .saturating_add(1)
            .saturating_sub(buf.len())
            .min(chunk.len());
        if max_read == 0 {
            return DrainOutcome::TooLarge;
        }
        match pipe.read(&mut chunk[..max_read]) {
            Ok(0) => return DrainOutcome::Eof,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > limit {
                    return DrainOutcome::TooLarge;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => return DrainOutcome::WouldBlock,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return DrainOutcome::Error(err),
        }
    }
}

#[cfg(unix)]
fn collect_child_output_unix(
    child: &mut std::process::Child,
    deadline: Instant,
    timeout: Duration,
    limit: usize,
    is_mutating: bool,
) -> Result<BoundedOutput, LocalCliError> {
    use std::os::fd::AsRawFd;

    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    if let Some(ref pipe) = stdout_pipe
        && let Err(err) = unix_io::set_nonblocking(pipe.as_raw_fd())
    {
        kill_process_tree(child);
        return Err(post_spawn_io_error(
            format!("Failed to set stdout nonblocking: {err}"),
            is_mutating,
        ));
    }
    if let Some(ref pipe) = stderr_pipe
        && let Err(err) = unix_io::set_nonblocking(pipe.as_raw_fd())
    {
        kill_process_tree(child);
        return Err(post_spawn_io_error(
            format!("Failed to set stderr nonblocking: {err}"),
            is_mutating,
        ));
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut exit_status: Option<ExitStatus> = None;

    loop {
        if let Some(ref mut pipe) = stdout_pipe {
            match drain_nonblocking_pipe(pipe, &mut stdout_buf, limit, deadline) {
                DrainOutcome::WouldBlock => {}
                DrainOutcome::Eof => stdout_pipe = None,
                DrainOutcome::TooLarge => {
                    kill_process_tree(child);
                    return Err(output_too_large_error(limit, is_mutating));
                }
                DrainOutcome::Timeout => {
                    return Err(handle_deadline_exceeded(
                        child,
                        child_pid,
                        exit_status.is_some(),
                        "stdout",
                        timeout,
                    ));
                }
                DrainOutcome::Error(err) => {
                    kill_process_tree(child);
                    return Err(post_spawn_io_error(
                        format!("Failed reading local CLI stdout: {err}"),
                        is_mutating,
                    ));
                }
            }
        }
        if let Some(ref mut pipe) = stderr_pipe {
            match drain_nonblocking_pipe(pipe, &mut stderr_buf, limit, deadline) {
                DrainOutcome::WouldBlock => {}
                DrainOutcome::Eof => stderr_pipe = None,
                DrainOutcome::TooLarge => {
                    kill_process_tree(child);
                    return Err(output_too_large_error(limit, is_mutating));
                }
                DrainOutcome::Timeout => {
                    return Err(handle_deadline_exceeded(
                        child,
                        child_pid,
                        exit_status.is_some(),
                        "stderr",
                        timeout,
                    ));
                }
                DrainOutcome::Error(err) => {
                    kill_process_tree(child);
                    return Err(post_spawn_io_error(
                        format!("Failed reading local CLI stderr: {err}"),
                        is_mutating,
                    ));
                }
            }
        }

        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exit_status = Some(status),
                Ok(None) => {}
                Err(err) => {
                    kill_process_tree(child);
                    return Err(post_spawn_io_error(
                        format!("Failed waiting for local CLI process: {err}"),
                        is_mutating,
                    ));
                }
            }
        }

        if let Some(status) = exit_status
            && stdout_pipe.is_none()
            && stderr_pipe.is_none()
        {
            return Ok(BoundedOutput {
                status,
                stdout: stdout_buf,
                stderr: stderr_buf,
            });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let stream_name = if stdout_pipe.is_some() {
                "stdout"
            } else {
                "stderr"
            };
            return Err(handle_deadline_exceeded(
                child,
                child_pid,
                exit_status.is_some(),
                stream_name,
                timeout,
            ));
        }

        let mut fds = [
            unix_io::PollFd {
                fd: stdout_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: unix_io::POLLIN,
                revents: 0,
            },
            unix_io::PollFd {
                fd: stderr_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: unix_io::POLLIN,
                revents: 0,
            },
        ];
        let active_fds =
            &mut fds[..usize::from(stdout_pipe.is_some()) + usize::from(stderr_pipe.is_some())];
        if stdout_pipe.is_none()
            && let Some(pipe) = stderr_pipe.as_ref()
        {
            active_fds[0].fd = pipe.as_raw_fd();
        }
        let max_wait = if exit_status.is_none() {
            remaining.min(Duration::from_millis(10))
        } else {
            remaining
        };
        if active_fds.is_empty() {
            thread::sleep(max_wait);
            continue;
        }
        let timeout_ms = max_wait.as_millis().min(i32::MAX as u128) as i32;
        if let Err(err) = unix_io::poll_fds(active_fds, timeout_ms)
            && err.kind() != ErrorKind::Interrupted
        {
            kill_process_tree(child);
            return Err(post_spawn_io_error(
                format!("Failed polling local CLI pipes: {err}"),
                is_mutating,
            ));
        }
    }
}

#[cfg(unix)]
fn handle_deadline_exceeded(
    child: &mut std::process::Child,
    child_pid: u32,
    parent_exited: bool,
    stream_name: &str,
    timeout: Duration,
) -> LocalCliError {
    if parent_exited {
        kill_process_group(child_pid);
        LocalCliError::Unconfirmed {
            reason: format!(
                "Local CLI {stream_name} remained open past {}ms deadline after parent exit; process group terminated.",
                timeout.as_millis()
            ),
        }
    } else {
        kill_process_tree(child);
        LocalCliError::Unconfirmed {
            reason: format!(
                "Local CLI command timed out after {}ms and was terminated.",
                timeout.as_millis()
            ),
        }
    }
}

#[cfg(windows)]
fn collect_child_output_fallback(
    child: &mut std::process::Child,
    deadline: Instant,
    timeout: Duration,
    limit: usize,
    is_mutating: bool,
) -> Result<BoundedOutput, LocalCliError> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            buffer: *mut c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }

    fn drain(
        pipe: &mut (impl Read + AsRawHandle),
        buf: &mut Vec<u8>,
        limit: usize,
    ) -> io::Result<bool> {
        use std::ffi::c_void;
        use std::ptr::null_mut;
        let mut available = 0;
        let ok = unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                null_mut::<c_void>(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(109) {
                Ok(true)
            } else {
                Err(err)
            };
        }
        let count = (available as usize)
            .min(8192)
            .min(limit.saturating_add(1).saturating_sub(buf.len()));
        if count > 0 {
            let mut chunk = vec![0; count];
            let n = pipe.read(&mut chunk)?;
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(false)
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        let result = (|| -> io::Result<()> {
            if let Some(pipe) = stdout_pipe.as_mut()
                && drain(pipe, &mut stdout, limit)?
            {
                stdout_pipe = None;
            }
            if let Some(pipe) = stderr_pipe.as_mut()
                && drain(pipe, &mut stderr, limit)?
            {
                stderr_pipe = None;
            }
            Ok(())
        })();
        if let Err(err) = result {
            kill_process_tree(child);
            return Err(post_spawn_io_error(
                format!("Reading local CLI pipes: {err}"),
                is_mutating,
            ));
        }
        if stdout.len() > limit || stderr.len() > limit {
            kill_process_tree(child);
            return Err(output_too_large_error(limit, is_mutating));
        }
        match child.try_wait() {
            Ok(Some(status)) if stdout_pipe.is_none() && stderr_pipe.is_none() => {
                return Ok(BoundedOutput {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(_) => {}
            Err(err) => {
                kill_process_tree(child);
                return Err(post_spawn_io_error(
                    format!("Waiting for local CLI: {err}"),
                    is_mutating,
                ));
            }
        }
        if Instant::now() >= deadline {
            kill_process_tree(child);
            return Err(LocalCliError::Unconfirmed {
                reason: format!(
                    "Local CLI command exceeded {}ms deadline.",
                    timeout.as_millis()
                ),
            });
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(any(unix, windows)))]
fn collect_child_output_fallback(
    child: &mut std::process::Child,
    _: Instant,
    _: Duration,
    _: usize,
    _: bool,
) -> Result<BoundedOutput, LocalCliError> {
    kill_process_tree(child);
    Err(LocalCliError::Unsupported {
        reason: "Bounded pipe collection is unavailable on this platform.".into(),
    })
}

fn output_too_large_error(limit: usize, is_mutating: bool) -> LocalCliError {
    if is_mutating {
        LocalCliError::Unconfirmed {
            reason: format!(
                "Mutating local CLI output exceeded {limit}-byte limit; outcome is unconfirmed (do not auto-retry)."
            ),
        }
    } else {
        LocalCliError::OutputTooLarge { limit_bytes: limit }
    }
}

fn post_spawn_io_error(reason: String, is_mutating: bool) -> LocalCliError {
    if is_mutating {
        LocalCliError::Unconfirmed {
            reason: format!(
                "Mutating local CLI I/O failed; outcome is unconfirmed (do not auto-retry): {reason}"
            ),
        }
    } else {
        LocalCliError::Io { reason }
    }
}

pub(in crate::env::local_cli) fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    unix_io::kill_pg(pid);
    #[cfg(not(unix))]
    let _ = pid;
}

fn kill_process_tree(child: &mut std::process::Child) {
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}
