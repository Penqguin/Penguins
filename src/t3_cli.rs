//! Direct passthrough to the installed `t3` CLI binary.
//!
//! Dispatches Penguins' explicit `penguins t3 ...` escape and native `t3`
//! top-level subcommands directly to the installed `t3` executable found on
//! `PATH`, preserving raw OS arguments, standard streams, extra file
//! descriptors, and exit/signal status while avoiding recursive self-invocation.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// Explicit escape prefix that always forwards remaining arguments to `t3`.
pub const ESCAPE_COMMAND: &str = "t3";

/// Legacy depth marker retained for compatibility with existing unit tests.
/// `exec_passthrough` uses [`FORWARD_GUARD_ENV`] and clears this variable so
/// descendants of older T3 Code services are not blocked.
pub const RECURSION_GUARD_ENV: &str = "PENGUINS_T3_FORWARD_DEPTH";

/// Single-hop depth limit for legacy [`next_forward_depth`].
#[allow(dead_code)]
const MAX_FORWARD_DEPTH: u32 = 1;

/// Environment variable recording the active `penguins` -> `t3` forward guard
/// as `v2:<pid>` (for non-script binaries) or `v2:<pid>:wrapper` (for `#!`
/// wrapper scripts, or `.cmd`/`.bat` scripts on Windows).
///
/// The guard rejects same-PID `exec` re-entry and immediate-parent non-`exec`
/// loops while the guarded parent PID is still a shell script interpreter,
/// without carrying arbitrary invocation history or imposing a depth cap on
/// legitimate descendants.
pub const FORWARD_GUARD_ENV: &str = "PENGUINS_T3_FORWARD_GUARD";

/// Prefix for the current [`FORWARD_GUARD_ENV`] wire format.
const FORWARD_GUARD_PREFIX: &str = "v2";

/// Marker appended to [`FORWARD_GUARD_ENV`] when forwarding to a wrapper script.
const FORWARD_GUARD_WRAPPER_MARKER: &str = "wrapper";

/// Native top-level subcommands reported by the installed `t3 --help`
/// (`t3 v0.1.18-nightly.20261222.6640`).
///
/// New or colliding commands and top-level `t3` flags remain reachable via
/// `penguins t3 ...`.
pub const NATIVE_SUBCOMMANDS: &[&str] = &[
    "help",
    "serve",
    "app",
    "pair",
    "auth",
    "environment",
    "mcp",
    "browser",
    "project",
    "thread",
    "usage",
    "feedback",
    "workflow",
    "up",
    "status",
    "service",
    "update",
    "install",
    "uninstall",
    "theme",
    "trace",
    "doctor",
    "policy",
    "triage",
    "connect",
];

/// Returns `true` when `name` matches a native `t3` top-level subcommand.
pub fn is_native_subcommand(name: &str) -> bool {
    NATIVE_SUBCOMMANDS.contains(&name)
}

/// If `args` targets the installed `t3` CLI (either via the explicit `t3`
/// escape or a native `t3` top-level subcommand), returns the exact raw OS
/// arguments to pass through to `t3`.
pub fn extract_passthrough_args(args: &[OsString]) -> Option<Vec<OsString>> {
    let first = args.first()?;
    if first == OsStr::new(ESCAPE_COMMAND) {
        return Some(args[1..].to_vec());
    }
    if first.to_str().is_some_and(is_native_subcommand) {
        return Some(args.to_vec());
    }
    None
}

/// Formats the `t3` forwarding section shown by `penguins --help`.
pub fn help_section() -> String {
    "\
T3 CODE CLI:
  penguins <T3_SUBCOMMAND> [ARGS...]  Forward a native `t3` subcommand directly
  penguins t3 [ARGS...]               Explicit escape for `t3` flags, <cwd>,
                                      collisions, or unlisted subcommands

  Forwarded native `t3` subcommands (exact raw args, streams, and exit status):
    help, serve, app, pair, auth, environment, mcp, browser, project, thread,
    usage, feedback, workflow, up, status, service, update, install, uninstall,
    theme, trace, doctor, policy, triage, connect

  Distinction:
    - Bare `penguins` opens the Penguins TUI (use `penguins t3` for bare `t3`).
    - `-h`/`--help` and `-V`/`--version` belong to Penguins; use
      `penguins t3 --help` / `penguins t3 --version` for T3 Code flags.
    - `penguins help [ARGS...]` forwards to `t3 help [ARGS...]`.
    - Destructive or mutating `t3` commands (such as `uninstall`, `update`,
      `install`, `doctor --fix`, `service`, `up`, `connect`, `project remove`,
      and `auth`) act directly on your installed T3 Code setup/data, not Penguins.
    - See docs/t3-cli.md for full command distinctions and safety notes."
        .to_owned()
}

/// Executes the installed `t3` CLI with raw `args`.
///
/// On Unix this replaces the current process via `exec` so stdin/stdout/stderr,
/// TTY ownership, inherited file descriptors (such as `--bootstrap-fd`),
/// signals, and exact exit/signal status are preserved without a wrapper process.
pub fn exec_passthrough(args: &[OsString]) -> Result<ExitCode, String> {
    let raw_guard = std::env::var_os(FORWARD_GUARD_ENV);
    let current_pid = std::process::id();
    let parent_pid = current_parent_pid();
    check_forward_guard(
        raw_guard.as_deref(),
        current_pid,
        parent_pid,
        is_process_shell_interpreter,
    )?;
    let current_exe = std::env::current_exe().ok();
    let candidates =
        resolve_t3_candidates(std::env::var_os("PATH").as_deref(), current_exe.as_deref())?;

    let mut last_permission_error: Option<(PathBuf, std::io::Error)> = None;
    for t3_path in candidates {
        let next_guard = format_forward_guard(current_pid, is_wrapper_script(&t3_path));
        let mut cmd = Command::new(&t3_path);
        cmd.args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .env(FORWARD_GUARD_ENV, &next_guard)
            .env_remove(RECURSION_GUARD_ENV);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let err = cmd.exec();
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                last_permission_error = Some((t3_path, err));
                continue;
            }
            return Err(format!("Failed to execute `{}`: {err}", t3_path.display()));
        }

        #[cfg(not(unix))]
        {
            match cmd.status() {
                Ok(status) => {
                    let code = status
                        .code()
                        .and_then(|c| u8::try_from(c).ok())
                        .unwrap_or(1);
                    return Ok(ExitCode::from(code));
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    last_permission_error = Some((t3_path, err));
                    continue;
                }
                Err(err) => {
                    return Err(format!("Failed to execute `{}`: {err}", t3_path.display()));
                }
            }
        }
    }

    if let Some((t3_path, err)) = last_permission_error {
        Err(format!("Failed to execute `{}`: {err}", t3_path.display()))
    } else {
        Err("The T3 Code CLI (`t3`) was not found on PATH.".to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedForwardGuard {
    pid: u32,
    is_wrapper: bool,
}

fn recursion_guard_error() -> String {
    "Refusing to recursively invoke `t3` through `penguins` (recursion guard triggered).".to_owned()
}

fn invalid_forward_guard_error() -> String {
    format!("Refusing to recursively invoke `t3` through `penguins` (invalid {FORWARD_GUARD_ENV}).")
}

pub(crate) fn format_forward_guard(current_pid: u32, is_wrapper: bool) -> String {
    if is_wrapper {
        format!("{FORWARD_GUARD_PREFIX}:{current_pid}:{FORWARD_GUARD_WRAPPER_MARKER}")
    } else {
        format!("{FORWARD_GUARD_PREFIX}:{current_pid}")
    }
}

fn parse_forward_guard(raw: Option<&OsStr>) -> Result<Option<ParsedForwardGuard>, String> {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let text = raw.to_str().ok_or_else(invalid_forward_guard_error)?;

    if let Some(rest) = text.strip_prefix("v2:") {
        let (pid_str, is_wrapper) = match rest.split_once(':') {
            Some((pid_str, marker)) if marker == FORWARD_GUARD_WRAPPER_MARKER => (pid_str, true),
            Some(_) => return Err(invalid_forward_guard_error()),
            None => (rest, false),
        };
        let pid = pid_str
            .parse::<u32>()
            .map_err(|_| invalid_forward_guard_error())?;
        return Ok(Some(ParsedForwardGuard { pid, is_wrapper }));
    }

    // Legacy `<pid>:<hops>` format from older `penguins` binaries: keep the
    // same-PID `exec` check, but drop the old arbitrary hop cap for descendants.
    let (pid_str, hops_str) = text
        .split_once(':')
        .ok_or_else(invalid_forward_guard_error)?;
    let pid = pid_str
        .parse::<u32>()
        .map_err(|_| invalid_forward_guard_error())?;
    let _hops = hops_str
        .parse::<u32>()
        .map_err(|_| invalid_forward_guard_error())?;
    Ok(Some(ParsedForwardGuard {
        pid,
        is_wrapper: false,
    }))
}

pub(crate) fn check_forward_guard(
    raw: Option<&OsStr>,
    current_pid: u32,
    parent_pid: Option<u32>,
    is_shell_interpreter: impl FnOnce(u32) -> Result<bool, String>,
) -> Result<(), String> {
    let Some(guard) = parse_forward_guard(raw)? else {
        return Ok(());
    };
    if guard.pid == current_pid {
        return Err(recursion_guard_error());
    }
    if guard.is_wrapper && parent_pid == Some(guard.pid) {
        match is_shell_interpreter(guard.pid) {
            Ok(true) => return Err(recursion_guard_error()),
            Ok(false) => {}
            Err(reason) => {
                return Err(format!(
                    "Refusing to recursively invoke `t3` through `penguins` (unable to verify parent wrapper process: {reason})."
                ));
            }
        }
    }
    Ok(())
}

/// Validates the active forward guard for `current_pid` and returns the next
/// `v2:<pid>` marker to pass to `t3` without imposing an arbitrary hop cap.
#[allow(dead_code)]
pub fn next_forward_guard(raw: Option<&OsStr>, current_pid: u32) -> Result<String, String> {
    if let Some(guard) = parse_forward_guard(raw)?
        && guard.pid == current_pid
    {
        return Err(recursion_guard_error());
    }
    Ok(format_forward_guard(current_pid, false))
}

pub(crate) fn current_parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(std::os::unix::process::parent_id())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn is_shell_interpreter_name(raw_name: &str) -> bool {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_suffix(" (deleted)").unwrap_or(trimmed);
    let base = Path::new(trimmed)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(trimmed);
    let base = base.strip_prefix('-').unwrap_or(base);
    matches!(
        base,
        "sh" | "bash"
            | "dash"
            | "ash"
            | "zsh"
            | "ksh"
            | "ksh93"
            | "mksh"
            | "pdksh"
            | "oksh"
            | "yash"
            | "csh"
            | "tcsh"
            | "fish"
            | "busybox"
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn is_process_shell_interpreter(pid: u32) -> Result<bool, String> {
    let comm_path = format!("/proc/{pid}/comm");
    let exe_path = format!("/proc/{pid}/exe");

    let mut saw_value = false;
    if let Ok(comm_text) = fs::read_to_string(&comm_path) {
        let trimmed = comm_text.trim();
        if !trimmed.is_empty() {
            saw_value = true;
            if is_shell_interpreter_name(trimmed) {
                return Ok(true);
            }
        }
    }
    if let Ok(exe_target) = fs::read_link(&exe_path) {
        let exe_text = exe_target.to_string_lossy();
        if !exe_text.trim().is_empty() {
            saw_value = true;
            if is_shell_interpreter_name(&exe_text) {
                return Ok(true);
            }
        }
    }

    if saw_value {
        Ok(false)
    } else {
        Err(format!("could not read {comm_path} or {exe_path}"))
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn is_process_shell_interpreter(pid: u32) -> Result<bool, String> {
    let pid_arg = pid.to_string();
    let mut last_err = String::new();
    for ps_bin in ["/bin/ps", "/usr/bin/ps"] {
        match Command::new(ps_bin)
            .args(["-p", &pid_arg, "-o", "comm="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            Ok(output) => {
                if !output.status.success() {
                    return Err(format!("{ps_bin} exited with status {}", output.status));
                }
                let comm = String::from_utf8(output.stdout)
                    .map_err(|_| format!("{ps_bin} returned non-UTF-8 process name"))?;
                let trimmed = comm.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "{ps_bin} returned empty process name for PID {pid}"
                    ));
                }
                return Ok(is_shell_interpreter_name(trimmed));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                last_err = err.to_string();
                continue;
            }
            Err(err) => {
                return Err(format!("failed to run {ps_bin}: {err}"));
            }
        }
    }
    Err(format!("could not locate ps binary ({last_err})"))
}

#[cfg(not(unix))]
fn is_process_shell_interpreter(_pid: u32) -> Result<bool, String> {
    Err("parent process inspection is unsupported on this platform".to_owned())
}

pub(crate) fn is_wrapper_script(path: &Path) -> bool {
    #[cfg(not(unix))]
    if path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        return true;
    }

    use std::io::Read;
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    let Ok(n) = file.read(&mut magic) else {
        return false;
    };
    n == 2 && magic == *b"#!"
}

/// Legacy single-hop depth counter validation retained for existing unit tests.
#[allow(dead_code)]
pub fn next_forward_depth(raw: Option<&OsStr>) -> Result<u32, String> {
    let Some(raw) = raw else {
        return Ok(1);
    };
    let text = raw.to_str().ok_or_else(|| {
        format!("Refusing to recursively invoke `t3` through `penguins` (invalid {RECURSION_GUARD_ENV}).")
    })?;
    if text.is_empty() {
        return Ok(1);
    }
    let depth = text.parse::<u32>().map_err(|_| {
        format!("Refusing to recursively invoke `t3` through `penguins` (invalid {RECURSION_GUARD_ENV}).")
    })?;
    if depth >= MAX_FORWARD_DEPTH {
        return Err(
            "Refusing to recursively invoke `t3` through `penguins` (recursion guard triggered)."
                .to_owned(),
        );
    }
    Ok(depth + 1)
}

#[derive(Debug, Default)]
struct FileIdentity {
    canonical: Option<PathBuf>,
    #[cfg(unix)]
    unix_id: Option<(u64, u64)>,
}

impl FileIdentity {
    fn from_path(path: &Path) -> Self {
        let canonical = fs::canonicalize(path).ok();
        #[cfg(unix)]
        let unix_id = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
        };
        Self {
            canonical,
            #[cfg(unix)]
            unix_id,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if let (Some(a), Some(b)) = (self.unix_id, other.unix_id)
            && a == b
        {
            return true;
        }
        matches!((&self.canonical, &other.canonical), (Some(a), Some(b)) if a == b)
    }
}

/// Searches `PATH` for the first executable `t3` candidate that is not the
/// running `penguins` binary itself.
///
/// An unset `PATH` returns an error; an explicitly empty `PATH` (`""`) or any
/// empty `PATH` segment searches the current working directory (`.`).
#[allow(dead_code)]
pub fn resolve_t3_executable(
    path_var: Option<&OsStr>,
    current_exe: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_t3_candidates(path_var, current_exe).map(|mut candidates| candidates.remove(0))
}

fn resolve_t3_candidates(
    path_var: Option<&OsStr>,
    current_exe: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    let Some(path_var) = path_var else {
        return Err("The T3 Code CLI (`t3`) was not found on PATH.".to_owned());
    };
    let self_id = current_exe.map(FileIdentity::from_path);
    let mut saw_self = false;
    let mut candidates = Vec::new();

    let dirs: Vec<PathBuf> = if path_var.is_empty() {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(path_var).collect()
    };

    for dir in dirs {
        let base = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir.as_path()
        };
        for name in candidate_names() {
            let candidate = base.join(name);
            if !is_executable_file(&candidate) {
                continue;
            }
            if let Some(ref self_id) = self_id {
                let candidate_id = FileIdentity::from_path(&candidate);
                if self_id.matches(&candidate_id) {
                    saw_self = true;
                    continue;
                }
            }
            candidates.push(candidate);
        }
    }

    if !candidates.is_empty() {
        return Ok(candidates);
    }
    if saw_self {
        Err(
            "Refusing to recursively invoke `t3`: every executable `t3` on PATH resolves to this `penguins` binary."
                .to_owned(),
        )
    } else {
        Err("The T3 Code CLI (`t3`) was not found on PATH.".to_owned())
    }
}

#[cfg(unix)]
fn candidate_names() -> &'static [&'static str] {
    &["t3"]
}

#[cfg(not(unix))]
fn candidate_names() -> &'static [&'static str] {
    &["t3.exe", "t3.cmd", "t3.bat", "t3"]
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_guard_scopes_to_same_pid_and_immediate_shell_parent() {
        let mut probed = false;
        // Same PID is rejected regardless of wrapper marker.
        for raw in ["v2:100", "v2:100:wrapper", "100:1"] {
            let err = check_forward_guard(Some(OsStr::new(raw)), 100, Some(99), |_| {
                probed = true;
                Ok(false)
            })
            .expect_err("same PID must be rejected");
            assert!(err.to_lowercase().contains("recurs"));
        }
        assert!(!probed, "same PID check should not probe parent process");

        // Non-wrapper guard from immediate parent does not probe parent process.
        check_forward_guard(Some(OsStr::new("v2:100")), 101, Some(100), |_| {
            probed = true;
            Ok(true)
        })
        .expect("non-wrapper guard from different PID should succeed");
        assert!(!probed);

        // Wrapper guard from non-immediate parent (descendant) does not probe.
        check_forward_guard(Some(OsStr::new("v2:100:wrapper")), 102, Some(101), |_| {
            probed = true;
            Ok(true)
        })
        .expect("wrapper guard from descendant should succeed");
        assert!(!probed);

        // Wrapper guard from immediate parent still running a shell is rejected.
        let err = check_forward_guard(Some(OsStr::new("v2:100:wrapper")), 101, Some(100), |pid| {
            assert_eq!(pid, 100);
            Ok(true)
        })
        .expect_err("immediate shell wrapper parent must be rejected");
        assert!(err.to_lowercase().contains("recurs"));

        // Wrapper guard from immediate parent that exec'd a real backend succeeds.
        check_forward_guard(Some(OsStr::new("v2:100:wrapper")), 101, Some(100), |pid| {
            assert_eq!(pid, 100);
            Ok(false)
        })
        .expect("wrapper parent replaced by real backend should succeed");

        // Wrapper guard fails safely when parent process inspection fails.
        let err = check_forward_guard(Some(OsStr::new("v2:100:wrapper")), 101, Some(100), |_| {
            Err("ps failed".to_owned())
        })
        .expect_err("failed parent inspection must fail safely");
        assert!(err.to_lowercase().contains("recurs"));
    }

    #[test]
    fn format_guard_marks_only_wrapper_scripts() {
        assert_eq!(format_forward_guard(42, false), "v2:42");
        assert_eq!(format_forward_guard(42, true), "v2:42:wrapper");
        let exe = std::env::current_exe().expect("current_exe");
        assert!(
            !is_wrapper_script(&exe),
            "test binary should not be detected as a wrapper script"
        );
    }

    #[test]
    fn shell_interpreter_name_matching() {
        for shell in [
            "sh",
            "/bin/sh",
            "/usr/bin/bash",
            "-zsh",
            "dash",
            "ash",
            "ksh",
            "mksh",
            "fish",
            "csh",
            "tcsh",
            "/usr/bin/dash (deleted)",
            "busybox",
            " /bin/sh \n",
        ] {
            assert!(
                is_shell_interpreter_name(shell),
                "expected `{shell}` to be recognized as a shell interpreter"
            );
        }

        for non_shell in [
            "",
            "   ",
            "t3",
            "/usr/local/bin/t3-backend",
            "node",
            "/usr/bin/node",
            "python3",
            "shell-helper",
            "shortcut",
            "bash-wrapper-bin",
            "mysh",
        ] {
            assert!(
                !is_shell_interpreter_name(non_shell),
                "expected `{non_shell}` NOT to be recognized as a shell interpreter"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn current_test_binary_is_not_reported_as_shell_interpreter() {
        assert_eq!(
            is_process_shell_interpreter(std::process::id()),
            Ok(false),
            "compiled test binary should not look like a shell interpreter"
        );
    }

    #[test]
    fn legacy_and_malformed_forward_guard_handling() {
        assert_eq!(
            next_forward_guard(Some(OsStr::new("123:99")), 456),
            Ok("v2:456".to_owned())
        );
        assert!(next_forward_guard(Some(OsStr::new("123:1")), 123).is_err());

        for bad in [
            "not-a-guard",
            "v2:",
            "v2:abc",
            "v2:123:",
            "v2:123:deadbeef",
            "v2:123:GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGG",
            "v2:123:wrapper:extra",
            "123:abc",
            "abc:1",
        ] {
            assert!(
                parse_forward_guard(Some(OsStr::new(bad))).is_err(),
                "expected malformed guard `{bad}` to be rejected"
            );
        }
    }
}
