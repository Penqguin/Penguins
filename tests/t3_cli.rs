//! End-to-end tests for forwarding native `t3` CLI commands from `penguins`.
//!
//! Uses isolated temporary directories with stub `t3` executables on `PATH` so
//! tests never mutate the real installed T3 Code installation or data directory.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PENGUINS_BIN: &str = env!("CARGO_BIN_EXE_penguins");

/// Exact top-level subcommands reported by the installed `t3 --help`.
const NATIVE_T3_SUBCOMMANDS: &[&str] = &[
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

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "penguins-t3-cli-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).expect("stat script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod script");
    }
}

fn run_penguins(path_env: &OsStr, args: &[impl AsRef<OsStr>]) -> Output {
    Command::new(PENGUINS_BIN)
        .args(args)
        .env("PATH", path_env)
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .env_remove("PENGUINS_T3_PASSTHROUGH")
        .output()
        .expect("run penguins")
}

#[cfg(unix)]
fn run_penguins_with_env_and_stdin(
    path_env: &OsStr,
    args: &[impl AsRef<OsStr>],
    stdin_bytes: &[u8],
) -> Output {
    let mut child = Command::new(PENGUINS_BIN)
        .args(args)
        .env("PATH", path_env)
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .env_remove("PENGUINS_T3_PASSTHROUGH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn penguins");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(stdin_bytes)
        .expect("write stdin");
    child.wait_with_output().expect("wait penguins")
}

#[test]
fn forwards_all_native_t3_subcommands_directly_with_raw_args() {
    let dir = TempDir::new("all-subcommands");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        "#!/bin/sh\nprintf 'ARG_COUNT=%s\\n' \"$#\"\nfor a in \"$@\"; do printf 'ARG=[%s]\\n' \"$a\"; done\n",
    );

    for sub in NATIVE_T3_SUBCOMMANDS {
        let output = run_penguins(
            dir.path().as_os_str(),
            &[*sub, "--help", "-V", "a b", "", "--project", "x"],
        );
        assert!(
            output.status.success(),
            "subcommand `{sub}` failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = format!(
            "ARG_COUNT=7\nARG=[{sub}]\nARG=[--help]\nARG=[-V]\nARG=[a b]\nARG=[]\nARG=[--project]\nARG=[x]\n"
        );
        assert_eq!(stdout, expected, "unexpected args forwarded for `{sub}`");
    }
}

#[test]
fn explicit_t3_escape_forwards_collisions_flags_and_empty_args() {
    let dir = TempDir::new("escape");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        "#!/bin/sh\nprintf 'COUNT=%s\\n' \"$#\"\nfor a in \"$@\"; do printf '[%s]\\n' \"$a\"; done\n",
    );

    let bare = run_penguins(dir.path().as_os_str(), &["t3"]);
    assert!(bare.status.success());
    assert_eq!(String::from_utf8_lossy(&bare.stdout), "COUNT=0\n");

    let collided = run_penguins(
        dir.path().as_os_str(),
        &[
            "t3",
            "--version",
            "-h",
            "--port",
            "4000",
            "--no-browser",
            "t3",
            "__hub",
            "--",
            "-p",
            "proj",
        ],
    );
    assert!(collided.status.success());
    assert_eq!(
        String::from_utf8_lossy(&collided.stdout),
        "COUNT=10\n[--version]\n[-h]\n[--port]\n[4000]\n[--no-browser]\n[t3]\n[__hub]\n[--]\n[-p]\n[proj]\n"
    );
}

#[test]
fn preserves_stdin_stdout_stderr_and_exit_status() {
    let dir = TempDir::new("streams-status");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        "#!/bin/sh\nprintf 'OUT:'\n/bin/cat\nprintf '\\nERR:boom\\n' >&2\nexit 42\n",
    );

    let output = run_penguins_with_env_and_stdin(
        dir.path().as_os_str(),
        &["status", "--json"],
        b"hello\x00world",
    );
    assert_eq!(output.status.code(), Some(42));
    assert_eq!(output.stdout, b"OUT:hello\x00world");
    assert_eq!(output.stderr, b"\nERR:boom\n");
}

#[cfg(unix)]
#[test]
fn preserves_non_utf8_raw_args_and_signal_exit() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::ExitStatusExt;

    let dir = TempDir::new("raw-bytes");
    let args_file = dir.path().join("captured.bin");
    let stub = dir.path().join("t3");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$2\" > '{}'\nexit 0\n",
        args_file.display()
    );
    write_executable(&stub, &script);

    let raw = OsStr::from_bytes(b"bad-\xff-\xfe-bytes");
    let output = run_penguins(
        dir.path().as_os_str(),
        &[
            OsString::from("t3"),
            OsString::from("serve"),
            raw.to_os_string(),
        ],
    );
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&args_file).unwrap(), b"bad-\xff-\xfe-bytes");

    let sig_stub = dir.path().join("t3");
    write_executable(&sig_stub, "#!/bin/sh\nkill -TERM $$\n");
    let sig_out = run_penguins(dir.path().as_os_str(), &["status"]);
    assert_eq!(sig_out.status.signal(), Some(15));
}

#[cfg(unix)]
#[test]
fn skips_self_symlink_and_finds_real_t3_later_on_path() {
    let self_dir = TempDir::new("self-link");
    let real_dir = TempDir::new("real-bin");
    std::os::unix::fs::symlink(PENGUINS_BIN, self_dir.path().join("t3")).expect("symlink t3");
    write_executable(
        &real_dir.path().join("t3"),
        "#!/bin/sh\nprintf 'REAL_T3:%s\\n' \"$*\"\n",
    );

    let path_env = std::env::join_paths([self_dir.path(), real_dir.path()]).unwrap();
    let output = run_penguins(&path_env, &["status", "--json"]);
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "REAL_T3:status --json\n"
    );
}

#[cfg(unix)]
#[test]
fn refuses_self_only_symlink_without_recursing() {
    let self_dir = TempDir::new("self-only");
    std::os::unix::fs::symlink(PENGUINS_BIN, self_dir.path().join("t3")).expect("symlink t3");

    let output = run_penguins(self_dir.path().as_os_str(), &["t3", "status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurs") || stderr.contains("itself"),
        "expected recursion message, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn stops_wrapper_script_recursion_on_first_reentry() {
    let dir = TempDir::new("wrapper-loop");
    let count_file = dir.path().join("hits.txt");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nprintf 'x\\n' >> '{}'\nexec '{}' t3 \"$@\"\n",
            count_file.display(),
            PENGUINS_BIN
        ),
    );

    let output = run_penguins(dir.path().as_os_str(), &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurse") || stderr.contains("recursion"),
        "expected recursion error, got: {stderr}"
    );
    let hits = fs::read_to_string(&count_file).unwrap_or_default();
    assert_eq!(
        hits.lines().count(),
        1,
        "wrapper must only be invoked once before recursion guard stops it"
    );
}

#[cfg(unix)]
#[test]
fn stops_non_exec_wrapper_script_recursion() {
    let dir = TempDir::new("non-exec-wrapper-loop");
    let count_file = dir.path().join("hits.txt");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nprintf 'x\\n' >> '{}'\n'{}' t3 \"$@\"\n",
            count_file.display(),
            PENGUINS_BIN
        ),
    );

    let output = run_penguins(dir.path().as_os_str(), &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurse") || stderr.contains("recursion"),
        "expected recursion error, got: {stderr}"
    );
    let hits = fs::read_to_string(&count_file).unwrap_or_default();
    let hit_count = hits.lines().count();
    assert_eq!(
        hit_count, 1,
        "non-exec wrapper repeating identical invocation must stop on first re-entry, got: {hit_count}"
    );
}

#[cfg(unix)]
#[test]
fn stops_symlinked_and_cyclic_non_exec_wrapper_recursion() {
    let dir_a = TempDir::new("wrapper-sym-a");
    let dir_b = TempDir::new("wrapper-sym-b");
    let count_file = dir_a.path().join("hits.txt");
    let real_wrapper = dir_a.path().join("t3");
    write_executable(
        &real_wrapper,
        &format!(
            "#!/bin/sh\nprintf 'x\\n' >> '{}'\nPATH='{}' '{}' t3 \"$@\"\n",
            count_file.display(),
            dir_b.path().display(),
            PENGUINS_BIN
        ),
    );
    std::os::unix::fs::symlink(&real_wrapper, dir_b.path().join("t3")).expect("symlink wrapper");

    let output = run_penguins(dir_a.path().as_os_str(), &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurs"),
        "expected recursion error for symlinked wrapper, got: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&count_file)
            .unwrap_or_default()
            .lines()
            .count(),
        1
    );

    let cycle_dir = TempDir::new("wrapper-cycle");
    let cycle_hits = cycle_dir.path().join("hits.txt");
    write_executable(
        &cycle_dir.path().join("t3"),
        &format!(
            "#!/bin/sh\nprintf 'x\\n' >> '{}'\nif [ \"$1\" = \"status\" ]; then\n  '{}' doctor\nelse\n  '{}' status\nfi\n",
            cycle_hits.display(),
            PENGUINS_BIN,
            PENGUINS_BIN
        ),
    );

    let cycle_out = run_penguins(cycle_dir.path().as_os_str(), &["status"]);
    assert!(!cycle_out.status.success());
    let cycle_stderr = String::from_utf8_lossy(&cycle_out.stderr).to_lowercase();
    assert!(
        cycle_stderr.contains("recurs"),
        "expected recursion error for cyclic wrapper, got: {cycle_stderr}"
    );
    let cycle_count = fs::read_to_string(&cycle_hits)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        cycle_count, 1,
        "2-step cyclic non-exec wrapper should stop on first re-entry, got: {cycle_count}"
    );
}

#[cfg(unix)]
#[test]
fn stops_non_exec_wrapper_loop_with_changing_arguments() {
    let dir = TempDir::new("wrapper-changing-args");
    let count_file = dir.path().join("hits.txt");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nn=0\nif [ -f '{0}' ]; then n=$(cat '{0}'); fi\nn=$((n + 1))\nprintf '%s\\n' \"$n\" > '{0}'\nif [ \"$n\" -gt 70 ]; then\n  printf 'BYPASSED=%s\\n' \"$n\"\n  exit 0\nfi\n'{1}' thread \"hop-$n\"\n",
            count_file.display(),
            PENGUINS_BIN
        ),
    );

    let output = run_penguins(dir.path().as_os_str(), &["thread", "hop-0"]);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("BYPASSED="));
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurs"),
        "expected recursion error for changing-arg wrapper loop, got: {stderr}"
    );
    let hits = fs::read_to_string(&count_file)
        .unwrap_or_default()
        .trim()
        .to_owned();
    assert_eq!(
        hits, "1",
        "non-exec wrapper changing arguments must stop on first re-entry, got hit count: {hits}"
    );
}

#[cfg(unix)]
#[test]
fn launcher_script_exec_backend_allows_identical_argv_descendant() {
    let dir = TempDir::new("launcher-exec-backend");
    let backend_src = dir.path().join("backend.rs");
    let backend_bin = dir.path().join("real-t3-backend");
    fs::write(
        &backend_src,
        r#"use std::convert::TryFrom;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let expected_guard = format!("v2:{}:wrapper", std::process::id());
    let actual_guard = std::env::var("PENGUINS_T3_FORWARD_GUARD").unwrap_or_default();
    if actual_guard != expected_guard {
        eprintln!("unexpected guard: got `{actual_guard}`, expected `{expected_guard}`");
        return ExitCode::from(2);
    }
    if std::env::var_os("PENGUINS_TEST_BACKEND_NESTED").is_some() {
        println!("BACKEND_NESTED_OK:{}", args.join(" "));
        return ExitCode::SUCCESS;
    }
    let penguins = std::env::var_os("PENGUINS_TEST_BIN").expect("PENGUINS_TEST_BIN");
    let out = Command::new(penguins)
        .args(&args)
        .env("PENGUINS_TEST_BACKEND_NESTED", "1")
        .output()
        .expect("spawn nested penguins");
    if !out.status.success() {
        eprintln!("nested stderr: {}", String::from_utf8_lossy(&out.stderr));
        return ExitCode::from(out.status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1));
    }
    print!("{}", String::from_utf8_lossy(&out.stdout));
    ExitCode::SUCCESS
}
"#,
    )
    .expect("write backend source");

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let compile = Command::new(rustc)
        .args([
            OsStr::new("--edition=2021"),
            backend_src.as_os_str(),
            OsStr::new("-o"),
            backend_bin.as_os_str(),
        ])
        .output()
        .expect("run rustc");
    assert!(
        compile.status.success(),
        "failed to compile test backend: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let launcher = dir.path().join("t3");
    write_executable(
        &launcher,
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", backend_bin.display()),
    );

    let output = Command::new(PENGUINS_BIN)
        .args(["status", "--json"])
        .env("PATH", dir.path())
        .env("PENGUINS_TEST_BIN", PENGUINS_BIN)
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins via launcher exec backend");
    assert!(
        output.status.success(),
        "real backend exec'd by POSIX launcher must be allowed to invoke penguins with identical argv: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "BACKEND_NESTED_OK:status --json\n"
    );
}

#[cfg(unix)]
#[test]
fn deep_descendants_past_eight_hops_succeed() {
    let dir = TempDir::new("deep-descendants");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nshift\nhop=\"$1\"\nif [ \"$hop\" -lt 12 ]; then\n  next=$((hop + 1))\n  /bin/sh -c '\"{0}\" thread \"$1\"; rc=$?; exit \"$rc\"' _ \"$next\"\n  exit $?\nfi\nprintf 'DEEP_OK:%s\\n' \"$hop\"\n",
            PENGUINS_BIN
        ),
    );

    let output = run_penguins(dir.path().as_os_str(), &["thread", "1"]);
    assert!(
        output.status.success(),
        "12-hop descendant chain should succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "DEEP_OK:12\n");

    let legacy_deep = Command::new(PENGUINS_BIN)
        .args(["thread", "12"])
        .env("PATH", dir.path())
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env("PENGUINS_T3_FORWARD_GUARD", "999999:12")
        .output()
        .expect("run penguins with legacy guard past old cap");
    assert!(
        legacy_deep.status.success(),
        "legacy guard from another PID should not enforce old 8-hop cap: stderr={}",
        String::from_utf8_lossy(&legacy_deep.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&legacy_deep.stdout), "DEEP_OK:12\n");
}

#[cfg(unix)]
#[test]
fn real_binary_does_not_record_wrapper_signature_in_forward_guard() {
    let env_bin = Path::new("/usr/bin/env");
    if !env_bin.exists() {
        return;
    }
    let dir = TempDir::new("real-binary-guard");
    std::os::unix::fs::symlink(env_bin, dir.path().join("t3")).expect("symlink /usr/bin/env");

    let output = Command::new(PENGUINS_BIN)
        .args(["t3"])
        .env("PATH", dir.path())
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env("PENGUINS_T3_FORWARD_GUARD", "v2:999999")
        .output()
        .expect("run penguins forwarding to real binary");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let guard_line = stdout
        .lines()
        .find(|line| line.starts_with("PENGUINS_T3_FORWARD_GUARD="))
        .expect("PENGUINS_T3_FORWARD_GUARD missing from child env");
    let value = guard_line
        .strip_prefix("PENGUINS_T3_FORWARD_GUARD=")
        .unwrap();
    let parts: Vec<&str> = value.split(':').collect();
    assert_eq!(
        parts.len(),
        2,
        "real binary guard must be `v2:<pid>` without wrapper signature, got: {value}"
    );
    assert_eq!(parts[0], "v2");
    assert!(parts[1].parse::<u32>().is_ok(), "invalid pid in {value}");
}

#[cfg(unix)]
#[test]
fn t3_service_descendants_and_legacy_depth_marker_can_invoke_penguins() {
    let dir = TempDir::new("service-descendant");
    let stub = dir.path().join("t3");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"serve\" ]; then\n  /bin/sh -c '\"{0}\" status && \"{0}\" t3 --version'\n  exit $?\nfi\nprintf 'REAL_T3:%s\\n' \"$*\"\n",
            PENGUINS_BIN
        ),
    );

    let output = run_penguins(dir.path().as_os_str(), &["serve"]);
    assert!(
        output.status.success(),
        "descendant calls should succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "REAL_T3:status\nREAL_T3:--version\n"
    );

    let legacy = Command::new(PENGUINS_BIN)
        .args(["status"])
        .env("PATH", dir.path())
        .env("PENGUINS_T3_FORWARD_DEPTH", "1")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins with legacy depth marker");
    assert!(
        legacy.status.success(),
        "legacy PENGUINS_T3_FORWARD_DEPTH=1 should not block later calls: stderr={}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&legacy.stdout), "REAL_T3:status\n");
}

#[test]
fn rejects_malformed_forward_guard_env() {
    let dir = TempDir::new("bad-guard");
    let stub = dir.path().join("t3");
    write_executable(&stub, "#!/bin/sh\nprintf 'SHOULD_NOT_RUN\\n'\n");

    let output = Command::new(PENGUINS_BIN)
        .args(["status"])
        .env("PATH", dir.path())
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env("PENGUINS_T3_FORWARD_GUARD", "not-a-guard")
        .output()
        .expect("run penguins with malformed guard");
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SHOULD_NOT_RUN"));
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurs"),
        "expected recursion guard error, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn skips_inaccessible_executable_mode_on_eacces_and_tries_next_path_entry() {
    use std::os::unix::fs::PermissionsExt;

    let denied_dir = TempDir::new("eacces-first");
    let real_dir = TempDir::new("eacces-second");
    let denied = denied_dir.path().join("t3");
    fs::write(&denied, "#!/bin/sh\nprintf 'DENIED\\n'\n").expect("write denied stub");
    // Has the `other` execute bit (passes `mode & 0o111 != 0`) while denying
    // owner execution (triggers EACCES for non-root).
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o001)).expect("chmod 0o001");

    let real = real_dir.path().join("t3");
    write_executable(&real, "#!/bin/sh\nprintf 'SECOND_T3:%s\\n' \"$*\"\n");

    let path_env = std::env::join_paths([denied_dir.path(), real_dir.path()]).unwrap();
    let output = run_penguins(&path_env, &["status", "--json"]);
    assert!(
        output.status.success(),
        "should fall through after EACCES: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "SECOND_T3:status --json\n"
    );

    let only_denied = run_penguins(denied_dir.path().as_os_str(), &["status"]);
    assert!(!only_denied.status.success());
    let stderr = String::from_utf8_lossy(&only_denied.stderr);
    assert!(
        stderr.contains("Permission denied") || stderr.contains("permission denied"),
        "expected permission denied error when only candidate fails EACCES, got: {stderr}"
    );
}

#[test]
fn empty_path_searches_cwd_while_unset_path_does_not() {
    let dir = TempDir::new("empty-path-cwd");
    let stub = dir.path().join("t3");
    write_executable(&stub, "#!/bin/sh\nprintf 'CWD_T3:%s\\n' \"$*\"\n");

    let empty_path = Command::new(PENGUINS_BIN)
        .args(["status", "--json"])
        .current_dir(dir.path())
        .env("PATH", "")
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins with empty PATH");
    assert!(
        empty_path.status.success(),
        "empty PATH should search cwd: stderr={}",
        String::from_utf8_lossy(&empty_path.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&empty_path.stdout),
        "CWD_T3:status --json\n"
    );

    let unset_path = Command::new(PENGUINS_BIN)
        .args(["status"])
        .current_dir(dir.path())
        .env_remove("PATH")
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins with unset PATH");
    assert!(!unset_path.status.success());
    let stderr = String::from_utf8_lossy(&unset_path.stderr);
    assert!(
        stderr.contains("t3") && stderr.contains("PATH"),
        "expected missing t3 message for unset PATH, got: {stderr}"
    );

    let empty_dir = TempDir::new("empty-path-no-t3");
    let missing = Command::new(PENGUINS_BIN)
        .args(["status"])
        .current_dir(empty_dir.path())
        .env("PATH", "")
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins with empty PATH and no ./t3");
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        missing_stderr.contains("t3") && missing_stderr.contains("PATH"),
        "expected missing t3 message for empty PATH without ./t3, got: {missing_stderr}"
    );
}

#[cfg(unix)]
#[test]
fn empty_path_refuses_self_symlink_in_cwd() {
    let dir = TempDir::new("empty-path-self");
    std::os::unix::fs::symlink(PENGUINS_BIN, dir.path().join("t3")).expect("symlink t3");

    let output = Command::new(PENGUINS_BIN)
        .args(["status"])
        .current_dir(dir.path())
        .env("PATH", "")
        .env_remove("PENGUINS_T3_FORWARD_DEPTH")
        .env_remove("PENGUINS_T3_FORWARD_GUARD")
        .output()
        .expect("run penguins with self ./t3 and empty PATH");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("recurs") || stderr.contains("itself"),
        "expected recursion error, got: {stderr}"
    );
}

#[test]
fn reports_clear_error_when_t3_is_missing_from_path() {
    let dir = TempDir::new("missing-t3");
    let output = run_penguins(dir.path().as_os_str(), &["status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("t3") && stderr.contains("PATH"),
        "expected missing t3 message, got: {stderr}"
    );
}

#[test]
fn help_and_version_stay_owned_by_penguins_and_document_t3_cli() {
    let dir = TempDir::new("penguins-flags");
    let stub = dir.path().join("t3");
    write_executable(&stub, "#!/bin/sh\nprintf 'SHOULD_NOT_RUN\\n'\nexit 99\n");

    let version = run_penguins(dir.path().as_os_str(), &["--version"]);
    assert!(version.status.success());
    let ver_out = String::from_utf8_lossy(&version.stdout);
    assert!(ver_out.starts_with("penguins "), "got: {ver_out}");

    let help = run_penguins(dir.path().as_os_str(), &["--help"]);
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_out.contains("penguins t3"),
        "help missing escape: {help_out}"
    );
    assert!(
        help_out.contains("uninstall") && help_out.to_lowercase().contains("destructive"),
        "help missing destructive command warning: {help_out}"
    );
    assert!(
        help_out.contains("docs/t3-cli.md"),
        "help missing doc pointer: {help_out}"
    );
    for sub in NATIVE_T3_SUBCOMMANDS {
        assert!(
            help_out.contains(sub),
            "help missing native t3 subcommand `{sub}`:\n{help_out}"
        );
    }
}

#[test]
fn existing_flags_and_internal_routes_are_not_hijacked_by_t3() {
    let dir = TempDir::new("no-hijack");
    let stub = dir.path().join("t3");
    write_executable(&stub, "#!/bin/sh\nprintf 'SHOULD_NOT_RUN\\n'\nexit 99\n");

    for args in [
        &["__hub"][..],
        &["__sidebar"][..],
        &["__thread"][..],
        &["--project"][..],
        &["unknown-subcommand"][..],
    ] {
        let output = run_penguins(dir.path().as_os_str(), args);
        assert!(!output.status.success());
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("SHOULD_NOT_RUN"),
            "args {args:?} unexpectedly hit stub t3"
        );
        assert!(
            output.status.code() != Some(99),
            "args {args:?} unexpectedly exited with stub code 99"
        );
    }

    let unknown = run_penguins(dir.path().as_os_str(), &["unknown-subcommand"]);
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        stderr.contains("penguins t3"),
        "unknown arg error should mention `penguins t3` escape: {stderr}"
    );
}
