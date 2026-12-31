//! Hub-resolved read-only local git helpers (L5, ADR-0016).
//!
//! Callers pass a `project_id` that the trusted local Hub resolves via
//! [`TrustedProjectRoot::resolve_from_hub`] against authoritative non-archived project
//! records. Every `git` invocation disables pagers, external diff drivers, textconv,
//! fsmonitor, hooks, color, and interactive prompts; outputs are sanitized and bounded.

use super::git_config;

use super::{
    DEFAULT_GIT_TIMEOUT, DEFAULT_MAX_DIAGNOSTIC_BYTES, DEFAULT_MAX_DIFF_BYTES,
    DEFAULT_MAX_DIFF_LINES, DEFAULT_MAX_GIT_ENTRIES, LocalCliError, err_in, err_rej,
    sanitize_bounded_line, sanitize_bounded_text, validate_git_relative_path,
};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

const PIPE_KILL_GRACE: Duration = Duration::from_millis(100);
const NULL_DEV: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

#[derive(Clone, Copy, Debug)]
pub struct HubProjectRef<'a> {
    pub id: &'a str,
    pub workspace_root: &'a str,
    pub archived: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedProjectRoot {
    project_id: String,
    path: PathBuf,
}

impl TrustedProjectRoot {
    pub fn resolve_from_hub<'a>(
        id: &str,
        projects: impl IntoIterator<Item = HubProjectRef<'a>>,
    ) -> Result<Self, LocalCliError> {
        if id.is_empty() || id.chars().any(char::is_control) {
            return Err(err_in("Invalid project id."));
        }
        let m = projects
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| err_rej(format!("Unknown Hub project `{id}`.")))?;
        if m.archived
            || m.workspace_root.is_empty()
            || m.workspace_root.chars().any(char::is_control)
            || !Path::new(m.workspace_root).is_absolute()
        {
            return Err(err_rej("Project archived or invalid root."));
        }
        let path = std::fs::canonicalize(m.workspace_root).map_err(|e| LocalCliError::Io {
            reason: sanitize_bounded_line(&e.to_string(), 256, None),
        })?;
        if !path.is_dir() {
            return Err(err_rej("Project root is not a directory."));
        }
        Ok(Self {
            project_id: id.to_owned(),
            path,
        })
    }
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopGitDiffScope {
    #[default]
    WorkingTree,
    Staged,
    Head,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum DesktopGitQuery {
    Status {
        project_id: String,
    },
    Diff {
        project_id: String,
        #[serde(default)]
        scope: DesktopGitDiffScope,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        stat_only: bool,
    },
    Branches {
        project_id: String,
    },
}
impl DesktopGitQuery {
    pub fn project_id(&self) -> &str {
        match self {
            Self::Status { project_id: p }
            | Self::Diff { project_id: p, .. }
            | Self::Branches { project_id: p } => p,
        }
    }
    pub fn validate(&self) -> Result<(), LocalCliError> {
        if self.project_id().is_empty() || self.project_id().chars().any(char::is_control) {
            return Err(err_in("Invalid project_id."));
        }
        if let Self::Diff { path: Some(p), .. } = self {
            validate_git_relative_path(p)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct DesktopGitConfig {
    pub git_binary: Option<PathBuf>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub max_diff_lines: usize,
    pub max_entries: usize,
}
impl Default for DesktopGitConfig {
    fn default() -> Self {
        Self {
            git_binary: None,
            timeout: DEFAULT_GIT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_DIFF_BYTES,
            max_diff_lines: DEFAULT_MAX_DIFF_LINES,
            max_entries: DEFAULT_MAX_GIT_ENTRIES,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopGitStatusEntry {
    pub code: String,
    pub path: String,
    #[serde(default)]
    pub orig_path: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopGitStatusReport {
    pub project_id: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub oid: Option<String>,
    #[serde(default)]
    pub upstream: Option<String>,
    #[serde(default)]
    pub ahead: Option<u32>,
    #[serde(default)]
    pub behind: Option<u32>,
    pub detached: bool,
    pub clean: bool,
    pub entries: Vec<DesktopGitStatusEntry>,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopGitDiffReport {
    pub project_id: String,
    pub scope: DesktopGitDiffScope,
    #[serde(default)]
    pub path: Option<String>,
    pub stat_only: bool,
    pub text: String,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopGitBranchEntry {
    pub name: String,
    pub refname: String,
    #[serde(default)]
    pub upstream: Option<String>,
    #[serde(default)]
    pub short_oid: Option<String>,
    pub is_head: bool,
    pub is_remote: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopGitBranchesReport {
    pub project_id: String,
    pub branches: Vec<DesktopGitBranchEntry>,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum DesktopGitReport {
    Status(DesktopGitStatusReport),
    Diff(DesktopGitDiffReport),
    Branches(DesktopGitBranchesReport),
}

pub(crate) struct SafeGitOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

pub(crate) fn push_safe_git_base_args(
    args: &mut Vec<String>,
    suppressions: &git_config::GitSuppressionOverrides,
    dir: &str,
) {
    let hooks = format!("core.hooksPath={NULL_DEV}");
    let attrs = format!("core.attributesFile={NULL_DEV}");
    args.extend(
        [
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.pager=cat",
            "-c",
            "pager.status=false",
            "-c",
            "pager.diff=false",
            "-c",
            "pager.for-each-ref=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            &hooks,
            "-c",
            "core.sshCommand=false",
            "-c",
            "core.askPass=false",
            "-c",
            "core.editor=false",
            "-c",
            "core.gitProxy=",
            "-c",
            &attrs,
            "-c",
            "credential.helper=",
            "-c",
            "gpg.program=false",
            "-c",
            "diff.external=",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "color.ui=never",
            "-c",
            "protocol.allow=never",
            "-c",
            "submodule.recurse=false",
            "-c",
            "gc.auto=0",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    suppressions.push_args(args);
    args.extend(["-C".to_owned(), dir.to_owned()]);
}

pub fn build_safe_git_args(
    root: &TrustedProjectRoot,
    q: &DesktopGitQuery,
) -> Result<Vec<String>, LocalCliError> {
    q.validate()?;
    if q.project_id() != root.project_id() {
        return Err(err_rej("Git project_id mismatch."));
    }
    let dir = root
        .path()
        .to_str()
        .ok_or_else(|| err_in("Project path not UTF-8."))?;
    let suppressions = git_config::inspect_repo(root)?;
    let mut a = Vec::new();
    push_safe_git_base_args(&mut a, &suppressions, dir);
    match q {
        DesktopGitQuery::Status { .. } => a.extend(["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"].map(str::to_owned)),
        DesktopGitQuery::Diff { scope, path, stat_only, .. } => {
            a.extend(["diff", "--no-ext-diff", "--no-textconv", "--no-color"].map(str::to_owned));
            if *stat_only { a.push("--stat".into()); }
            match scope { DesktopGitDiffScope::Staged => a.push("--staged".into()), DesktopGitDiffScope::Head => a.push("HEAD".into()), _ => {} }
            if let Some(p) = path { a.extend(["--".into(), p.clone()]); }
        }
        DesktopGitQuery::Branches { .. } => a.extend(["for-each-ref", "--format=%(HEAD)%00%(refname:short)%00%(refname)%00%(upstream:short)%00%(objectname:short)", "refs/heads", "refs/remotes"].map(str::to_owned)),
    }
    Ok(a)
}

pub fn parse_git_status_porcelain_v2_z(
    project_id: &str,
    stdout: &[u8],
    max: usize,
) -> DesktopGitStatusReport {
    let mut r = DesktopGitStatusReport {
        project_id: project_id.to_owned(),
        clean: true,
        ..Default::default()
    };
    let mut it = stdout.split(|&b| b == 0).filter(|x| !x.is_empty());
    let pe = |s: &str, skip: usize| {
        let mut p = s.splitn(skip + 2, ' ');
        Some((
            sanitize_bounded_line(p.next()?, 8, None),
            sanitize_bounded_line(p.nth(skip)?, 512, None),
        ))
    };
    while let Some(raw) = it.next() {
        let l = String::from_utf8_lossy(raw);
        let Some((k, rest)) = l.split_once(' ') else {
            continue;
        };
        match k {
            "#" => {
                if let Some((hk, hv)) = rest.split_once(' ') {
                    match hk {
                        "branch.oid" => {
                            r.oid = Some(sanitize_bounded_line(hv, 128, None))
                                .filter(|s| s != "(initial)")
                        }
                        "branch.head" if hv == "(detached)" => r.detached = true,
                        "branch.head" => r.branch = Some(sanitize_bounded_line(hv, 256, None)),
                        "branch.upstream" => {
                            r.upstream = Some(sanitize_bounded_line(hv, 256, None))
                        }
                        "branch.ab" => {
                            for t in hv.split_whitespace() {
                                if let Some(x) = t.strip_prefix('+') {
                                    r.ahead = x.parse().ok();
                                } else if let Some(x) = t.strip_prefix('-') {
                                    r.behind = x.parse().ok();
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "1" | "2" | "u" | "?" => {
                let e = match k {
                    "1" => pe(rest, 6).map(|(c, p)| (c, p, None)),
                    "2" => {
                        let o = it
                            .next()
                            .map(|b| sanitize_bounded_line(&String::from_utf8_lossy(b), 512, None));
                        pe(rest, 7).map(|(c, p)| (c, p, o))
                    }
                    "u" => pe(rest, 8).map(|(c, p)| (c, p, None)),
                    _ => Some(("??".into(), sanitize_bounded_line(rest, 512, None), None)),
                };
                if let Some((code, path, orig_path)) = e {
                    r.clean = false;
                    if max > 0 && r.entries.len() >= max {
                        r.truncated = true;
                    } else {
                        r.entries.push(DesktopGitStatusEntry {
                            code,
                            path,
                            orig_path,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    r
}

pub fn parse_git_branches_output(
    project_id: &str,
    stdout: &[u8],
    max: usize,
) -> DesktopGitBranchesReport {
    let mut r = DesktopGitBranchesReport {
        project_id: project_id.to_owned(),
        ..Default::default()
    };
    let opt = |v: Option<&str>, m| {
        v.filter(|s| !s.is_empty())
            .map(|s| sanitize_bounded_line(s, m, None))
    };
    for line in String::from_utf8_lossy(stdout)
        .lines()
        .filter(|l| !l.is_empty())
    {
        let mut f = line.split('\0');
        let (Some(h), Some(n), Some(rn)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if max > 0 && r.branches.len() >= max {
            r.truncated = true;
            break;
        }
        r.branches.push(DesktopGitBranchEntry {
            name: sanitize_bounded_line(n, 256, None),
            refname: sanitize_bounded_line(rn, 320, None),
            upstream: opt(f.next(), 256),
            short_oid: opt(f.next(), 64),
            is_head: h == "*",
            is_remote: rn.starts_with("refs/remotes/"),
        });
    }
    r
}

#[cfg(unix)]
unsafe extern "C" {
    fn fchdir(fd: std::ffi::c_int) -> std::ffi::c_int;
}

pub(crate) fn run_safe_git_raw(
    root_path: &Path,
    git_binary: Option<&Path>,
    args: &[String],
    timeout: Duration,
    max_output_bytes: usize,
    truncate_on_cap: bool,
) -> Result<SafeGitOutput, LocalCliError> {
    run_safe_git_raw_impl(
        root_path,
        #[cfg(unix)]
        None,
        git_binary,
        args,
        timeout,
        max_output_bytes,
        truncate_on_cap,
    )
}

#[cfg(unix)]
pub(crate) fn run_safe_git_raw_at(
    root_path: &Path,
    dir_fd: std::os::fd::BorrowedFd<'_>,
    git_binary: Option<&Path>,
    args: &[String],
    timeout: Duration,
    max_output_bytes: usize,
    truncate_on_cap: bool,
) -> Result<SafeGitOutput, LocalCliError> {
    run_safe_git_raw_impl(
        root_path,
        Some(dir_fd),
        git_binary,
        args,
        timeout,
        max_output_bytes,
        truncate_on_cap,
    )
}

fn run_safe_git_raw_impl(
    root_path: &Path,
    #[cfg(unix)] dir_fd: Option<std::os::fd::BorrowedFd<'_>>,
    git_binary: Option<&Path>,
    args: &[String],
    timeout: Duration,
    max_output_bytes: usize,
    truncate_on_cap: bool,
) -> Result<SafeGitOutput, LocalCliError> {
    let limit = max_output_bytes.max(128);
    let to = timeout.max(Duration::from_millis(50));
    let mut cmd = Command::new(git_binary.unwrap_or_else(|| Path::new("git")));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_git_env(&mut cmd, root_path);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        if let Some(fd) = dir_fd {
            let raw_fd = fd.as_raw_fd();
            // SAFETY: `fchdir` is async-signal-safe and `fd` remains open in the parent
            // across `spawn()`; `O_CLOEXEC` closes it on `exec`.
            unsafe {
                cmd.pre_exec(move || {
                    if fchdir(raw_fd) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            LocalCliError::Unsupported {
                reason: "`git` not found.".into(),
            }
        } else {
            LocalCliError::Io {
                reason: e.to_string(),
            }
        }
    })?;
    let child_pid = child.id();
    let stdout_exceeded = Arc::new(AtomicBool::new(false));
    // Dropping the guard stops readers even if a descendant escaped the process group.
    let cancelled = Arc::new(AtomicBool::new(false));
    let _reader_guard = ReaderGuard(cancelled.clone());
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let setup = stdout_pipe
            .as_ref()
            .map(|p| super::super::runner::set_pipe_nonblocking(p.as_raw_fd()))
            .transpose()
            .and_then(|_| {
                stderr_pipe
                    .as_ref()
                    .map(|p| super::super::runner::set_pipe_nonblocking(p.as_raw_fd()))
                    .transpose()
            });
        if let Err(err) = setup {
            kill_process_tree(&mut child);
            return Err(LocalCliError::Io {
                reason: err.to_string(),
            });
        }
    }
    let stdout_flag = stdout_exceeded.clone();
    let stdout_cancel = cancelled.clone();
    thread::spawn(move || {
        let _ = stdout_tx.send(read_bounded(
            stdout_pipe,
            limit,
            Some(&stdout_flag),
            &stdout_cancel,
        ));
    });
    thread::spawn(move || {
        let _ = stderr_tx.send(read_bounded(
            stderr_pipe,
            DEFAULT_MAX_DIAGNOSTIC_BYTES,
            None,
            &cancelled,
        ));
    });
    let dl = Instant::now() + to;
    let status = loop {
        if stdout_exceeded.load(Ordering::Acquire) {
            kill_process_tree(&mut child);
            let _ = stderr_rx.recv_timeout(PIPE_KILL_GRACE);
            if !truncate_on_cap {
                let _ = stdout_rx.recv_timeout(PIPE_KILL_GRACE);
                return Err(LocalCliError::OutputTooLarge { limit_bytes: limit });
            }
            let (stdout, _) = stdout_rx
                .recv_timeout(PIPE_KILL_GRACE)
                .map_err(|_| LocalCliError::Io {
                    reason: "stdout interrupted after cap.".into(),
                })?
                .map_err(|e| LocalCliError::Io {
                    reason: e.to_string(),
                })?;
            return Ok(SafeGitOutput {
                exit_code: None,
                success: false,
                stdout,
                stderr: Vec::new(),
                truncated: true,
            });
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    kill_process_tree(&mut child);
                    let _ = stdout_rx.recv_timeout(PIPE_KILL_GRACE);
                    let _ = stderr_rx.recv_timeout(PIPE_KILL_GRACE);
                    return Err(LocalCliError::Unconfirmed {
                        reason: format!("Local git timed out ({}ms).", to.as_millis()),
                    });
                }
                thread::sleep(rem.min(Duration::from_millis(10)));
            }
            Err(_) => {
                kill_process_tree(&mut child);
                let _ = stdout_rx.recv_timeout(PIPE_KILL_GRACE);
                let _ = stderr_rx.recv_timeout(PIPE_KILL_GRACE);
                return Err(LocalCliError::Io {
                    reason: "Wait git failed.".into(),
                });
            }
        }
    };
    let (stdout, hit) = collect_pipe(child_pid, &stdout_rx, dl, to, "stdout")?;
    let (stderr, _) = collect_pipe(child_pid, &stderr_rx, dl, to, "stderr")?;
    if hit && !truncate_on_cap {
        return Err(LocalCliError::OutputTooLarge { limit_bytes: limit });
    }
    Ok(SafeGitOutput {
        exit_code: status.code(),
        success: status.success(),
        stdout,
        stderr,
        truncated: hit,
    })
}

pub fn run_local_git_query(
    root: &TrustedProjectRoot,
    q: &DesktopGitQuery,
    cfg: &DesktopGitConfig,
) -> Result<DesktopGitReport, LocalCliError> {
    let args = build_safe_git_args(root, q)?;
    let trunc_out = matches!(q, DesktopGitQuery::Diff { .. });
    let out = run_safe_git_raw(
        root.path(),
        cfg.git_binary.as_deref(),
        &args,
        cfg.timeout,
        cfg.max_output_bytes,
        trunc_out,
    )?;
    if !(out.success || (trunc_out && out.truncated)) {
        let msg = sanitize_bounded_line(
            &String::from_utf8_lossy(if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            }),
            DEFAULT_MAX_DIAGNOSTIC_BYTES,
            None,
        );
        return Err(LocalCliError::Rejected {
            exit_code: out.exit_code,
            reason: if msg.is_empty() {
                format!(
                    "git exited {}.",
                    out.exit_code
                        .map_or_else(|| "signal".to_owned(), |c| c.to_string())
                )
            } else {
                msg
            },
        });
    }
    let pid = root.project_id().to_owned();
    Ok(match q {
        DesktopGitQuery::Status { .. } => DesktopGitReport::Status(
            parse_git_status_porcelain_v2_z(&pid, &out.stdout, cfg.max_entries),
        ),
        DesktopGitQuery::Diff { .. } => build_diff_report(&pid, q, cfg, &out.stdout, out.truncated),
        DesktopGitQuery::Branches { .. } => DesktopGitReport::Branches(parse_git_branches_output(
            &pid,
            &out.stdout,
            cfg.max_entries,
        )),
    })
}

fn build_diff_report(
    pid: &str,
    q: &DesktopGitQuery,
    cfg: &DesktopGitConfig,
    stdout: &[u8],
    hit: bool,
) -> DesktopGitReport {
    let DesktopGitQuery::Diff {
        scope,
        path,
        stat_only,
        ..
    } = q
    else {
        unreachable!("build_diff_report only called for Diff queries");
    };
    let s = sanitize_bounded_text(
        &String::from_utf8_lossy(stdout),
        cfg.max_output_bytes,
        cfg.max_diff_lines,
        None,
    );
    DesktopGitReport::Diff(DesktopGitDiffReport {
        project_id: pid.to_owned(),
        scope: *scope,
        path: path.clone(),
        stat_only: *stat_only,
        text: s.text,
        truncated: s.truncated || hit,
    })
}

fn isolate_git_env(cmd: &mut Command, root: &Path) {
    for (k, _) in std::env::vars_os() {
        let is_git = k.to_str().is_some_and(|s| {
            s.as_bytes()
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"GIT_"))
        });
        let is_helper = matches!(
            k.to_str(),
            Some("PAGER" | "EDITOR" | "VISUAL" | "SSH_ASKPASS" | "LESSOPEN")
        );
        if is_git || is_helper {
            cmd.env_remove(k);
        }
    }
    cmd.envs([
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", NULL_DEV),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0"),
        ("NO_COLOR", "1"),
        ("LC_ALL", "C"),
    ]);
    if let Some(parent) = root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
}

fn collect_pipe(
    child_pid: u32,
    rx: &mpsc::Receiver<io::Result<(Vec<u8>, bool)>>,
    dl: Instant,
    to: Duration,
    stream: &str,
) -> Result<(Vec<u8>, bool), LocalCliError> {
    let rem = dl.saturating_duration_since(Instant::now());
    match rx.recv_timeout(rem) {
        Ok(Ok(res)) => Ok(res),
        Ok(Err(e)) => Err(LocalCliError::Io {
            reason: e.to_string(),
        }),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            kill_process_group(child_pid);
            let _ = rx.recv_timeout(PIPE_KILL_GRACE);
            Err(LocalCliError::Unconfirmed {
                reason: format!(
                    "Local git {stream} stayed open past deadline ({}ms); process group terminated.",
                    to.as_millis()
                ),
            })
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(LocalCliError::Io {
            reason: format!("{stream} reader disconnected."),
        }),
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(target_os = "linux")]
    super::super::runner::kill_process_group(pid);
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let pgid = format!("-{pid}");
        let _ = Command::new("/bin/kill")
            .args(["-9", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn kill_process_tree(child: &mut Child) {
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

struct ReaderGuard(Arc<AtomicBool>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(windows)]
trait PipeRead: Read + std::os::windows::io::AsRawHandle {}
#[cfg(windows)]
impl<T: Read + std::os::windows::io::AsRawHandle> PipeRead for T {}
#[cfg(not(windows))]
trait PipeRead: Read {}
#[cfg(not(windows))]
impl<T: Read> PipeRead for T {}

fn read_bounded(
    pipe: Option<impl PipeRead>,
    limit: usize,
    exceeded: Option<&AtomicBool>,
    cancelled: &AtomicBool,
) -> io::Result<(Vec<u8>, bool)> {
    let Some(mut r) = pipe else {
        return Ok((Vec::new(), false));
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() <= limit && !cancelled.load(Ordering::Acquire) {
        let count = limit
            .saturating_add(1)
            .saturating_sub(buf.len())
            .min(chunk.len());
        #[cfg(windows)]
        let count = {
            use std::os::windows::io::AsRawHandle;
            match super::super::runner::pipe_available(r.as_raw_handle())? {
                None => break,
                Some(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Some(available) => count.min(available),
            }
        };
        match r.read(&mut chunk[..count]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(e),
        }
    }
    let hit = buf.len() > limit;
    if hit {
        buf.truncate(limit);
        if let Some(flag) = exceeded {
            flag.store(true, Ordering::Release);
        }
    }
    Ok((buf, hit))
}
