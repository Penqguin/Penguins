//! Batched read-only Git object inspection and budget-bounded content capture.
//!
//! Uses `git cat-file --batch-check` and `git cat-file --batch` with the same
//! config-suppression, environment isolation, process-group timeout, and bounded
//! output guarantees as `run_safe_git_raw`.

use super::super::hash::{encode_hex, is_binary_bytes, sha256_hex};
use super::super::types::{
    CapturedContent, FileMode, FileVersionDigest, ReviewError, SnapshotLimits,
};
use super::ReadOnlyGitContext;
use super::parser::validate_oid;
use crate::env::local_cli::desktop::push_safe_git_base_args;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

const BATCH_CHECK_CHUNK: usize = 512;
const BATCH_READ_MAX_OIDS: usize = 256;
const BATCH_READ_MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const PIPE_KILL_GRACE: Duration = Duration::from_millis(100);
const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;
const NULL_DEV: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

#[derive(Clone)]
pub(crate) struct CaptureBudgets {
    pub(crate) remaining_inline_bytes: usize,
    pub(crate) remaining_preview_bytes: usize,
}

impl CaptureBudgets {
    pub(crate) fn from_limits(limits: &SnapshotLimits) -> Self {
        let preview_cap = limits
            .max_preview_bytes
            .saturating_mul(32)
            .min(limits.max_total_inline_bytes)
            .min(SnapshotLimits::HARD_MAX_TOTAL_PREVIEW_BYTES);
        Self {
            remaining_inline_bytes: limits.max_total_inline_bytes,
            remaining_preview_bytes: preview_cap,
        }
    }
}

pub(crate) struct RawBlobData {
    pub(crate) byte_len: u64,
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

impl ReadOnlyGitContext {
    pub(crate) fn batch_check_blobs(
        &self,
        blob_oids: &[String],
    ) -> Result<BTreeMap<String, u64>, ReviewError> {
        let mut sizes = BTreeMap::new();
        let unique: Vec<String> = blob_oids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for oid in &unique {
            validate_oid(oid)?;
        }
        for chunk in unique.chunks(BATCH_CHECK_CHUNK) {
            let mut stdin_data = String::with_capacity(chunk.len() * 66);
            for oid in chunk {
                stdin_data.push_str(oid);
                stdin_data.push('\n');
            }
            let stdout = self.run_git_batch_ok(
                &[
                    "cat-file",
                    "--batch-check=%(objectname) %(objecttype) %(objectsize)",
                ],
                stdin_data.as_bytes(),
                chunk.len() * 128 + 4096,
            )?;
            let text = std::str::from_utf8(&stdout).map_err(|_| {
                ReviewError::GitFailed("Non-UTF-8 output from `git cat-file --batch-check`.".into())
            })?;
            for line in text.lines().filter(|l| !l.is_empty()) {
                let mut parts = line.split_whitespace();
                let (Some(oid), Some(kind), Some(size_str)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return Err(ReviewError::GitFailed(format!(
                        "Malformed `git cat-file --batch-check` line: `{line}`"
                    )));
                };
                if kind != "blob" {
                    return Err(ReviewError::GitFailed(format!(
                        "Expected Git blob for `{oid}`, found `{kind}`."
                    )));
                }
                let size = size_str.parse::<u64>().map_err(|e| {
                    ReviewError::GitFailed(format!("Parse blob size for `{oid}`: {e}"))
                })?;
                sizes.insert(oid.to_owned(), size);
            }
        }
        for oid in &unique {
            if !sizes.contains_key(oid) {
                return Err(ReviewError::GitFailed(format!(
                    "Missing blob `{oid}` in `git cat-file --batch-check`."
                )));
            }
        }
        Ok(sizes)
    }

    pub(crate) fn batch_read_blobs(
        &self,
        requests: &[(FileMode, String)],
        limits: &SnapshotLimits,
        inline_budget_hint: usize,
        preview_budget_hint: usize,
    ) -> Result<BTreeMap<String, RawBlobData>, ReviewError> {
        self.batch_read_blobs_with_sizes(
            requests,
            None,
            limits,
            inline_budget_hint,
            preview_budget_hint,
        )
    }

    pub(crate) fn batch_read_blobs_with_sizes(
        &self,
        requests: &[(FileMode, String)],
        known_sizes: Option<&BTreeMap<String, u64>>,
        limits: &SnapshotLimits,
        inline_budget_hint: usize,
        preview_budget_hint: usize,
    ) -> Result<BTreeMap<String, RawBlobData>, ReviewError> {
        let mut filtered_requests: Vec<(FileMode, String)> = Vec::new();
        let mut unique_oids: Vec<String> = Vec::new();
        let mut seen_oids: BTreeSet<String> = BTreeSet::new();
        for (mode, oid) in requests {
            if *mode == FileMode::Gitlink {
                continue;
            }
            validate_oid(oid)?;
            filtered_requests.push((*mode, oid.clone()));
            if seen_oids.insert(oid.clone()) {
                unique_oids.push(oid.clone());
            }
        }
        if unique_oids.is_empty() {
            return Ok(BTreeMap::new());
        }

        let mut sizes = BTreeMap::new();
        if let Some(prechecked) = known_sizes {
            for oid in &unique_oids {
                if let Some(&len) = prechecked.get(oid) {
                    sizes.insert(oid.clone(), len);
                }
            }
        }
        let missing_size_oids: Vec<String> = unique_oids
            .into_iter()
            .filter(|oid| !sizes.contains_key(oid))
            .collect();
        if !missing_size_oids.is_empty() {
            sizes.extend(self.batch_check_blobs(&missing_size_oids)?);
        }

        let mut results = BTreeMap::new();
        let mut budgets = CaptureBudgets {
            remaining_inline_bytes: inline_budget_hint,
            remaining_preview_bytes: preview_budget_hint,
        };
        let mut cursor = 0usize;

        while cursor < filtered_requests.len() {
            while cursor < filtered_requests.len() {
                let (mode, oid) = &filtered_requests[cursor];
                let Some(raw) = results.get(oid) else {
                    break;
                };
                advance_budget_for_raw(*mode, raw, limits, &mut budgets);
                cursor += 1;
            }
            if cursor >= filtered_requests.len() {
                break;
            }

            let mut sim_budgets = budgets.clone();
            let mut wave_batch: Vec<(String, u64)> = Vec::new();
            let mut wave_queued: BTreeSet<String> = BTreeSet::new();
            let mut wave_payload_sum = 0usize;

            for (mode, oid) in &filtered_requests[cursor..] {
                if let Some(raw) = results.get(oid) {
                    advance_budget_for_raw(*mode, raw, limits, &mut sim_budgets);
                    continue;
                }

                let byte_len = *sizes.get(oid).ok_or_else(|| {
                    ReviewError::GitFailed(format!("Missing size for blob `{oid}`."))
                })?;
                let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
                let is_symlink = *mode == FileMode::Symlink;
                let fits_content = len_usize <= limits.max_file_content_bytes;
                let fits_inline =
                    fits_content && (is_symlink || sim_budgets.remaining_inline_bytes >= len_usize);
                let preview_cap = preview_read_cap_for(limits, sim_budgets.remaining_preview_bytes);
                let small_preview = len_usize <= preview_cap;

                if fits_inline || small_preview {
                    if !wave_queued.contains(oid) {
                        if !wave_batch.is_empty()
                            && (wave_batch.len() >= BATCH_READ_MAX_OIDS
                                || wave_payload_sum.saturating_add(len_usize)
                                    > BATCH_READ_MAX_PAYLOAD_BYTES)
                        {
                            break;
                        }
                        wave_queued.insert(oid.clone());
                        wave_batch.push((oid.clone(), byte_len));
                        wave_payload_sum = wave_payload_sum.saturating_add(len_usize);
                    }
                    if fits_inline {
                        if is_symlink && sim_budgets.remaining_inline_bytes < len_usize {
                            sim_budgets.remaining_preview_bytes = sim_budgets
                                .remaining_preview_bytes
                                .saturating_sub(len_usize.min(limits.max_preview_bytes));
                        } else {
                            sim_budgets.remaining_inline_bytes =
                                sim_budgets.remaining_inline_bytes.saturating_sub(len_usize);
                        }
                    } else {
                        sim_budgets.remaining_preview_bytes = sim_budgets
                            .remaining_preview_bytes
                            .saturating_sub(len_usize.min(limits.max_preview_bytes));
                    }
                } else {
                    if !wave_batch.is_empty() {
                        break;
                    }
                    let read_limit = len_usize.min(preview_cap);
                    let truncate = len_usize > read_limit;
                    let out = self.run_git(&["cat-file", "blob", oid], read_limit, truncate)?;
                    if !(out.success || (truncate && out.truncated)) {
                        return Err(ReviewError::GitFailed(format!(
                            "git cat-file blob {oid} failed"
                        )));
                    }
                    results.insert(
                        oid.clone(),
                        RawBlobData {
                            byte_len,
                            bytes: out.stdout,
                            truncated: truncate || out.truncated,
                        },
                    );
                    break;
                }
            }

            if !wave_batch.is_empty() {
                let chunk_oids: Vec<String> = wave_batch.into_iter().map(|(o, _)| o).collect();
                self.fetch_blob_batch_chunk(&chunk_oids, wave_payload_sum, &mut results)?;
            }
        }

        Ok(results)
    }

    fn fetch_blob_batch_chunk(
        &self,
        chunk_oids: &[String],
        expected_payload_bytes: usize,
        out: &mut BTreeMap<String, RawBlobData>,
    ) -> Result<(), ReviewError> {
        let mut stdin_data = String::with_capacity(chunk_oids.len() * 66);
        for oid in chunk_oids {
            stdin_data.push_str(oid);
            stdin_data.push('\n');
        }
        let max_bytes = expected_payload_bytes
            .saturating_add(chunk_oids.len() * 128)
            .saturating_add(4096);
        let stdout = self.run_git_batch_ok(
            &[
                "cat-file",
                "--batch=%(objectname) %(objecttype) %(objectsize)",
            ],
            stdin_data.as_bytes(),
            max_bytes,
        )?;
        let mut pos = 0usize;
        for expected_oid in chunk_oids {
            let Some(nl_rel) = stdout[pos..].iter().position(|&b| b == b'\n') else {
                return Err(ReviewError::GitFailed(format!(
                    "Truncated `git cat-file --batch` header for `{expected_oid}`."
                )));
            };
            let header = std::str::from_utf8(&stdout[pos..pos + nl_rel]).map_err(|_| {
                ReviewError::GitFailed("Non-UTF-8 header in `git cat-file --batch`.".into())
            })?;
            pos += nl_rel + 1;

            let mut parts = header.split_whitespace();
            let (Some(oid), Some(kind), Some(size_str)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(ReviewError::GitFailed(format!(
                    "Malformed `git cat-file --batch` header `{header}`."
                )));
            };
            if kind != "blob" {
                return Err(ReviewError::GitFailed(format!(
                    "Expected blob in `git cat-file --batch` for `{oid}`, got `{kind}`."
                )));
            }
            let size = size_str
                .parse::<usize>()
                .map_err(|e| ReviewError::GitFailed(format!("Parse batch blob size: {e}")))?;
            if pos.saturating_add(size).saturating_add(1) > stdout.len() {
                return Err(ReviewError::GitFailed(format!(
                    "Truncated `git cat-file --batch` payload for `{oid}`."
                )));
            }
            let bytes = stdout[pos..pos + size].to_vec();
            pos += size;
            if stdout[pos] != b'\n' {
                return Err(ReviewError::GitFailed(format!(
                    "Missing trailing newline in `git cat-file --batch` for `{oid}`."
                )));
            }
            pos += 1;
            out.insert(
                oid.to_owned(),
                RawBlobData {
                    byte_len: size as u64,
                    bytes,
                    truncated: false,
                },
            );
        }
        Ok(())
    }

    fn run_git_batch_ok(
        &self,
        sub_args: &[&str],
        stdin_bytes: &[u8],
        max_output_bytes: usize,
    ) -> Result<Vec<u8>, ReviewError> {
        let mut args = Vec::new();
        push_safe_git_base_args(&mut args, &self.overrides, &self.checkout_str);
        args.extend(sub_args.iter().map(|s| (*s).to_owned()));
        run_safe_git_with_stdin(
            &self.checkout_path,
            &args,
            stdin_bytes,
            self.timeout,
            max_output_bytes,
        )
    }
}

fn preview_read_cap_for(limits: &SnapshotLimits, remaining_preview_bytes: usize) -> usize {
    if remaining_preview_bytes > 0 {
        limits
            .max_preview_bytes
            .min(remaining_preview_bytes)
            .max(8_192)
    } else {
        8_192
    }
    .min(super::MAX_BLOB_READ_BYTES)
}

fn advance_budget_for_raw(
    mode: FileMode,
    raw: &RawBlobData,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) {
    let is_binary = mode != FileMode::Symlink && is_binary_bytes(&raw.bytes);
    let bytes_truncated = raw.truncated || (raw.bytes.len() as u64) < raw.byte_len;
    let _ = build_captured_content_with_budgets_inner(
        mode,
        &raw.bytes,
        raw.byte_len,
        bytes_truncated,
        is_binary,
        limits,
        budgets,
    );
}

pub(crate) fn materialize_blob(
    mode: FileMode,
    blob_oid: &str,
    raw: &RawBlobData,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> (FileVersionDigest, Option<CapturedContent>) {
    let is_binary = mode != FileMode::Symlink && is_binary_bytes(&raw.bytes);
    let bytes_truncated = raw.truncated || (raw.bytes.len() as u64) < raw.byte_len;
    let sha256 = if !bytes_truncated {
        sha256_hex(&raw.bytes)
    } else {
        String::new()
    };
    let digest = FileVersionDigest {
        mode,
        byte_len: raw.byte_len,
        sha256,
        git_blob_oid: blob_oid.to_owned(),
        is_binary,
    };
    let content = build_captured_content_with_budgets_inner(
        mode,
        &raw.bytes,
        raw.byte_len,
        bytes_truncated,
        is_binary,
        limits,
        budgets,
    );
    (digest, content)
}

pub(crate) fn build_captured_content_with_budgets(
    mode: FileMode,
    bytes: &[u8],
    byte_len: u64,
    is_binary: bool,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> Option<CapturedContent> {
    let bytes_truncated = (bytes.len() as u64) < byte_len;
    build_captured_content_with_budgets_inner(
        mode,
        bytes,
        byte_len,
        bytes_truncated,
        is_binary,
        limits,
        budgets,
    )
}

fn build_captured_content_with_budgets_inner(
    mode: FileMode,
    bytes: &[u8],
    byte_len: u64,
    bytes_truncated: bool,
    is_binary: bool,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> Option<CapturedContent> {
    if mode == FileMode::Symlink {
        let cap = bytes
            .len()
            .min(limits.max_file_content_bytes.max(limits.max_preview_bytes))
            .min(
                budgets.remaining_inline_bytes.max(
                    limits
                        .max_preview_bytes
                        .min(budgets.remaining_preview_bytes),
                ),
            );
        if !bytes_truncated && cap == bytes.len() {
            let target = String::from_utf8_lossy(&bytes[..cap]).into_owned();
            if byte_len as usize <= budgets.remaining_inline_bytes {
                budgets.remaining_inline_bytes =
                    budgets.remaining_inline_bytes.saturating_sub(target.len());
            } else {
                budgets.remaining_preview_bytes =
                    budgets.remaining_preview_bytes.saturating_sub(target.len());
            }
            return Some(CapturedContent::Symlink { target });
        }
    }
    if is_binary {
        let max_hex_bytes = limits
            .max_preview_bytes
            .min(256)
            .min(budgets.remaining_preview_bytes / 2);
        let preview_len = bytes.len().min(max_hex_bytes);
        budgets.remaining_preview_bytes = budgets
            .remaining_preview_bytes
            .saturating_sub(preview_len * 2);
        return Some(CapturedContent::Binary {
            preview_hex: encode_hex(&bytes[..preview_len]),
        });
    }
    let len_usize = usize::try_from(byte_len).unwrap_or(usize::MAX);
    let oversized = bytes_truncated
        || len_usize > limits.max_file_content_bytes
        || budgets.remaining_inline_bytes < len_usize;
    if oversized {
        let max_prev = limits
            .max_preview_bytes
            .min(budgets.remaining_preview_bytes);
        let preview_len = bytes.len().min(max_prev);
        let mut preview = String::from_utf8_lossy(&bytes[..preview_len]).into_owned();
        let mut extra_trimmed = false;
        if preview.len() > max_prev {
            let mut end = max_prev;
            while end > 0 && !preview.is_char_boundary(end) {
                end -= 1;
            }
            preview.truncate(end);
            extra_trimmed = true;
        }
        budgets.remaining_preview_bytes = budgets
            .remaining_preview_bytes
            .saturating_sub(preview.len());
        return Some(CapturedContent::Oversized {
            preview_text: (!preview.is_empty()).then_some(preview),
            preview_truncated: bytes_truncated || len_usize > preview_len || extra_trimmed,
        });
    }
    let text = String::from_utf8_lossy(bytes).into_owned();
    budgets.remaining_inline_bytes = budgets.remaining_inline_bytes.saturating_sub(
        bytes
            .len()
            .max(text.len())
            .min(budgets.remaining_inline_bytes),
    );
    Some(CapturedContent::Text { text })
}

fn run_safe_git_with_stdin(
    root_path: &Path,
    args: &[String],
    stdin_bytes: &[u8],
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<Vec<u8>, ReviewError> {
    let limit = max_output_bytes.max(128);
    let to = timeout.max(Duration::from_millis(50));
    let mut cmd = Command::new("git");
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_git_env(&mut cmd, root_path);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ReviewError::GitFailed(format!("spawn git: {e}")))?;

    let mut stdin_pipe = child.stdin.take();
    let stdin_owned = stdin_bytes.to_vec();
    let writer_handle = thread::spawn(move || -> io::Result<()> {
        if let Some(mut w) = stdin_pipe.take() {
            w.write_all(&stdin_owned)?;
            w.flush()?;
        }
        Ok(())
    });

    let cancelled = Arc::new(AtomicBool::new(false));
    let stdout_exceeded = Arc::new(AtomicBool::new(false));
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let flag = stdout_exceeded.clone();
    let cancel_out = cancelled.clone();
    thread::spawn(move || {
        let _ = stdout_tx.send(read_bounded_sync(
            stdout_pipe,
            limit,
            Some(&flag),
            &cancel_out,
        ));
    });
    let cancel_err = cancelled.clone();
    thread::spawn(move || {
        let _ = stderr_tx.send(read_bounded_sync(
            stderr_pipe,
            MAX_DIAGNOSTIC_BYTES,
            None,
            &cancel_err,
        ));
    });

    let dl = Instant::now() + to;
    let status = loop {
        if stdout_exceeded.load(Ordering::Acquire) {
            cancelled.store(true, Ordering::Release);
            kill_process_tree(&mut child);
            let _ = stdout_rx.recv_timeout(PIPE_KILL_GRACE);
            let _ = stderr_rx.recv_timeout(PIPE_KILL_GRACE);
            let _ = writer_handle.join();
            return Err(ReviewError::GitFailed(format!(
                "Batched git output exceeded {limit} bytes."
            )));
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    cancelled.store(true, Ordering::Release);
                    kill_process_tree(&mut child);
                    let _ = stdout_rx.recv_timeout(PIPE_KILL_GRACE);
                    let _ = stderr_rx.recv_timeout(PIPE_KILL_GRACE);
                    let _ = writer_handle.join();
                    return Err(ReviewError::GitFailed(format!(
                        "Batched git timed out ({}ms).",
                        to.as_millis()
                    )));
                }
                thread::sleep(rem.min(Duration::from_millis(5)));
            }
            Err(e) => {
                cancelled.store(true, Ordering::Release);
                kill_process_tree(&mut child);
                let _ = writer_handle.join();
                return Err(ReviewError::GitFailed(format!("wait git: {e}")));
            }
        }
    };

    let _ = writer_handle.join();
    let rem = dl.saturating_duration_since(Instant::now());
    let (stdout, out_hit) = stdout_rx
        .recv_timeout(rem.max(PIPE_KILL_GRACE))
        .map_err(|_| ReviewError::GitFailed("batched git stdout timeout".into()))?
        .map_err(|e| ReviewError::GitFailed(format!("batched git stdout: {e}")))?;
    let (stderr, _) = stderr_rx
        .recv_timeout(PIPE_KILL_GRACE)
        .map_err(|_| ReviewError::GitFailed("batched git stderr timeout".into()))?
        .map_err(|e| ReviewError::GitFailed(format!("batched git stderr: {e}")))?;

    if out_hit {
        return Err(ReviewError::GitFailed(format!(
            "Batched git output exceeded {limit} bytes."
        )));
    }
    if !status.success() {
        let msg = String::from_utf8_lossy(if stderr.is_empty() { &stdout } else { &stderr })
            .trim()
            .to_owned();
        return Err(ReviewError::GitFailed(if msg.is_empty() {
            "batched git cat-file failed".into()
        } else {
            msg
        }));
    }
    Ok(stdout)
}

fn read_bounded_sync(
    pipe: Option<impl Read>,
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
        match r.read(&mut chunk[..count]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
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

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("/bin/kill")
            .args(["-9", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materialize_blob_honors_raw_truncated_even_with_ample_inline_budget() {
        let limits = SnapshotLimits {
            max_total_inline_bytes: 64 * 1024,
            max_preview_bytes: 8 * 1024,
            ..Default::default()
        };
        let mut budgets = CaptureBudgets::from_limits(&limits);
        let raw = RawBlobData {
            byte_len: 12 * 1024,
            bytes: vec![b'a'; 8 * 1024],
            truncated: true,
        };

        let (digest, content) = materialize_blob(
            FileMode::Regular,
            "0123456789abcdef0123456789abcdef01234567",
            &raw,
            &limits,
            &mut budgets,
        );
        assert!(digest.sha256.is_empty());
        assert_eq!(digest.byte_len, 12 * 1024);
        assert_eq!(budgets.remaining_inline_bytes, 64 * 1024);
        match content {
            Some(CapturedContent::Oversized {
                preview_text: Some(p),
                preview_truncated: true,
            }) => assert_eq!(p.len(), 8 * 1024),
            other => panic!("expected Oversized for truncated raw blob, got {other:?}"),
        }

        // Truncated symlink bytes must also never be labeled complete Symlink.
        let (_, sym_content) = materialize_blob(
            FileMode::Symlink,
            "0123456789abcdef0123456789abcdef01234567",
            &raw,
            &limits,
            &mut budgets,
        );
        assert!(matches!(
            sym_content,
            Some(CapturedContent::Oversized {
                preview_truncated: true,
                ..
            })
        ));
    }
}
