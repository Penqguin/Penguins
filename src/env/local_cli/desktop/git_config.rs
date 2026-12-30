//! Fail-closed local git repository boundary and config inspection (L5, ADR-0016).
//!
//! Reads `.git` metadata and config files directly in Rust (no extra subprocess spawn)
//! to reject ancestor discovery, partial clones / promisor remotes, `[include]` directives,
//! bare repositories, escaped `core.worktree`, and malformed config syntax, while collecting
//! configured filter, diff driver, and protocol names that must be suppressed via `-c`.

use super::{LocalCliError, TrustedProjectRoot, err_rej};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MAX_GIT_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_GITDIR_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Default)]
pub(crate) struct GitSuppressionOverrides {
    pub(super) filters: BTreeSet<String>,
    pub(super) diff_drivers: BTreeSet<String>,
    pub(super) protocols: BTreeSet<String>,
}

#[derive(Debug)]
pub(crate) struct InspectedGitRepo {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub overrides: GitSuppressionOverrides,
}

impl GitSuppressionOverrides {
    pub(crate) fn push_args(&self, args: &mut Vec<String>) {
        for name in &self.filters {
            for entry in [
                format!("filter.{name}.clean="),
                format!("filter.{name}.smudge="),
                format!("filter.{name}.process="),
                format!("filter.{name}.required=false"),
            ] {
                args.push("-c".into());
                args.push(entry);
            }
        }
        for name in &self.diff_drivers {
            for entry in [
                format!("diff.{name}.command="),
                format!("diff.{name}.textconv="),
            ] {
                args.push("-c".into());
                args.push(entry);
            }
        }
        for name in &self.protocols {
            args.push("-c".into());
            args.push(format!("protocol.{name}.allow=never"));
        }
    }
}

/// Validates that `root` is directly a git working tree (never via ancestor discovery)
/// and inspects its local config and pack metadata for unsafe features.
pub(super) fn inspect_repo(
    root: &TrustedProjectRoot,
) -> Result<GitSuppressionOverrides, LocalCliError> {
    inspect_repo_path(root.path()).map(|inspected| inspected.overrides)
}

/// Validates that `root_path` is directly a git working tree (never via ancestor discovery)
/// and returns canonical `git_dir`, `common_dir`, and safe suppression overrides.
pub(crate) fn inspect_repo_path(root_path: &Path) -> Result<InspectedGitRepo, LocalCliError> {
    let (gitdir, commondir) = resolve_git_dirs(root_path)?;
    check_unsafe_objects(&gitdir)?;
    if commondir != gitdir {
        check_unsafe_objects(&commondir)?;
    }

    let mut overrides = GitSuppressionOverrides::default();
    let mut visited = BTreeSet::new();
    for (cfg_path, optional) in [
        (commondir.join("config"), false),
        (gitdir.join("config"), true),
        (gitdir.join("config.worktree"), true),
    ] {
        let key = fs::canonicalize(&cfg_path).unwrap_or_else(|_| cfg_path.clone());
        if !visited.insert(key) {
            continue;
        }
        match read_bounded_text(&cfg_path, MAX_GIT_CONFIG_BYTES) {
            Ok(content) => parse_and_validate_config(&content, root_path, &gitdir, &mut overrides)?,
            Err(e) if optional && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if !optional && e.kind() == io::ErrorKind::NotFound => {
                return Err(err_rej("Git config file missing; failing closed."));
            }
            Err(_) => return Err(err_rej("Failed reading git config; failing closed.")),
        }
    }
    Ok(InspectedGitRepo {
        git_dir: gitdir,
        common_dir: commondir,
        overrides,
    })
}

fn resolve_git_dirs(root: &Path) -> Result<(PathBuf, PathBuf), LocalCliError> {
    let dot_git = root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).map_err(|_| {
        err_rej("Project root is not a git repository (ancestor discovery disabled).")
    })?;
    let gitdir_raw = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let text = read_bounded_text(&dot_git, MAX_GITDIR_FILE_BYTES)
            .map_err(|_| err_rej("Failed reading `.git` gitdir file; failing closed."))?;
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let target = trimmed
            .strip_prefix("gitdir: ")
            .filter(|s| !s.is_empty() && !s.contains('\0') && !s.contains('\n'))
            .ok_or_else(|| err_rej("Malformed `.git` gitdir file; failing closed."))?;
        let p = Path::new(target);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        }
    } else {
        return Err(err_rej("Unsupported `.git` entry type; failing closed."));
    };
    let gitdir = fs::canonicalize(&gitdir_raw)
        .map_err(|_| err_rej("Failed resolving gitdir; failing closed."))?;
    if !gitdir.is_dir() {
        return Err(err_rej("Resolved gitdir is not a directory."));
    }

    let commondir_file = gitdir.join("commondir");
    let commondir = match read_bounded_text(&commondir_file, MAX_GITDIR_FILE_BYTES) {
        Ok(text) => {
            let trimmed = text.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\n') {
                return Err(err_rej("Malformed `commondir` file; failing closed."));
            }
            let p = Path::new(trimmed);
            let raw = if p.is_absolute() {
                p.to_path_buf()
            } else {
                gitdir.join(p)
            };
            fs::canonicalize(&raw)
                .map_err(|_| err_rej("Failed resolving git commondir; failing closed."))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => gitdir.clone(),
        Err(_) => return Err(err_rej("Failed reading git commondir; failing closed.")),
    };
    Ok((gitdir, commondir))
}

fn check_unsafe_objects(dir: &Path) -> Result<(), LocalCliError> {
    let http_alt = dir.join("objects/info/http-alternates");
    if http_alt.exists() {
        return Err(err_rej("HTTP object alternates are disabled for safety."));
    }
    let pack_dir = dir.join("objects/pack");
    match fs::read_dir(&pack_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry
                    .map_err(|_| err_rej("Failed inspecting pack directory; failing closed."))?;
                if entry.path().extension().and_then(|e| e.to_str()) == Some("promisor") {
                    return Err(err_rej(
                        "Partial clone promisor pack detected; failing closed.",
                    ));
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(err_rej("Failed reading pack directory; failing closed.")),
    }
}

fn read_bounded_text(path: &Path, max_bytes: u64) -> io::Result<String> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config file too large or not a regular file",
        ));
    }
    let bytes = fs::read(path)?;
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NUL byte in git config",
        ));
    }
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8"))
}

fn parse_and_validate_config(
    content: &str,
    root: &Path,
    gitdir: &Path,
    out: &mut GitSuppressionOverrides,
) -> Result<(), LocalCliError> {
    let mut section = String::new();
    let mut subsection: Option<String> = None;
    let lines: Vec<&str> = content.lines().collect();
    let mut idx = 0;

    while idx < lines.len() {
        let mut line = lines[idx].to_owned();
        idx += 1;
        // Join git-config backslash continuations when outside quotes.
        while has_unquoted_trailing_backslash(&line)? {
            line.pop();
            if idx >= lines.len() {
                return Err(err_rej(
                    "Trailing continuation in git config; failing closed.",
                ));
            }
            line.push_str(lines[idx]);
            idx += 1;
        }
        let stripped_buf = strip_config_comment(&line)?;
        let stripped = stripped_buf.trim();
        if stripped.is_empty() {
            continue;
        }
        if let Some(rest) = stripped.strip_prefix('[') {
            let (sec, sub) = parse_section_header(rest)?;
            if sec == "include" || sec == "includeif" {
                return Err(err_rej(
                    "Git config `[include]`/`[includeIf]` is disabled for safety.",
                ));
            }
            section = sec;
            subsection = sub;
            continue;
        }
        if section.is_empty() {
            return Err(err_rej("Git config entry outside section; failing closed."));
        }
        let (key, value) = parse_config_entry(stripped)?;
        validate_entry(
            &section,
            subsection.as_deref(),
            &key,
            value.as_deref(),
            root,
            gitdir,
            out,
        )?;
    }
    Ok(())
}

fn validate_entry(
    section: &str,
    subsection: Option<&str>,
    key: &str,
    value: Option<&str>,
    root: &Path,
    gitdir: &Path,
    out: &mut GitSuppressionOverrides,
) -> Result<(), LocalCliError> {
    let is_truthy = |v: Option<&str>| match v {
        None => true,
        Some(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "on" | "1"
        ),
    };
    let non_empty = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());

    match (section, key) {
        ("extensions", "partialclone") if non_empty(value) => {
            return Err(err_rej("Partial clone repository is disabled for safety."));
        }
        ("core", "partialclonefilter") if non_empty(value) => {
            return Err(err_rej("Partial clone filter is disabled for safety."));
        }
        ("core", "bare") if is_truthy(value) => {
            return Err(err_rej("Bare git repository is not supported."));
        }
        ("core", "worktree") if non_empty(value) => {
            let wt = Path::new(value.unwrap());
            let resolved = if wt.is_absolute() {
                wt.to_path_buf()
            } else {
                gitdir.join(wt)
            };
            let canon = fs::canonicalize(&resolved)
                .map_err(|_| err_rej("Invalid `core.worktree`; failing closed."))?;
            if canon != root {
                return Err(err_rej(
                    "`core.worktree` points outside project root; failing closed.",
                ));
            }
        }
        ("remote", "promisor") if is_truthy(value) => {
            return Err(err_rej("Promisor remote is disabled for safety."));
        }
        ("remote", "partialclonefilter") if non_empty(value) => {
            return Err(err_rej(
                "Partial clone remote filter is disabled for safety.",
            ));
        }
        ("filter", "clean" | "smudge" | "process") if non_empty(value) => {
            let name = ensure_safe_subsection(subsection, "filter")?;
            out.filters.insert(name);
        }
        ("diff", "command" | "textconv") if non_empty(value) => {
            if let Some(sub) = subsection {
                out.diff_drivers
                    .insert(ensure_safe_subsection(Some(sub), "diff")?);
            }
        }
        ("protocol", "allow") => {
            if let Some(sub) = subsection {
                out.protocols
                    .insert(ensure_safe_subsection(Some(sub), "protocol")?);
            }
        }
        _ => {}
    }
    Ok(())
}

fn ensure_safe_subsection(sub: Option<&str>, kind: &str) -> Result<String, LocalCliError> {
    let name =
        sub.ok_or_else(|| err_rej(format!("Missing `{kind}` subsection; failing closed.")))?;
    if name.is_empty()
        || name.contains(['=', '\0', '\n', '\r'])
        || name.chars().any(char::is_control)
    {
        return Err(err_rej(format!(
            "Unsafe `{kind}` subsection name; failing closed."
        )));
    }
    Ok(name.to_owned())
}

fn has_unquoted_trailing_backslash(line: &str) -> Result<bool, LocalCliError> {
    let mut in_quotes = false;
    let mut escape = false;
    let mut last_unquoted_bs = false;
    for ch in line.chars() {
        last_unquoted_bs = false;
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '\\' => last_unquoted_bs = true,
            '"' => in_quotes = !in_quotes,
            _ => {}
        }
    }
    if escape {
        return Err(err_rej("Dangling escape in git config; failing closed."));
    }
    Ok(!in_quotes && last_unquoted_bs)
}

fn strip_config_comment(line: &str) -> Result<String, LocalCliError> {
    let mut out = String::with_capacity(line.len());
    let mut in_quotes = false;
    let mut escape = false;
    for ch in line.chars() {
        if escape {
            out.push(ch);
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                out.push(ch);
                escape = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                out.push(ch);
            }
            '#' | ';' if !in_quotes => break,
            _ => out.push(ch),
        }
    }
    if in_quotes {
        return Err(err_rej("Unclosed quote in git config; failing closed."));
    }
    Ok(out)
}

fn parse_section_header(rest: &str) -> Result<(String, Option<String>), LocalCliError> {
    let Some(end) = find_unquoted_char(rest, ']') else {
        return Err(err_rej(
            "Unclosed git config section header; failing closed.",
        ));
    };
    if !rest[end + 1..].trim().is_empty() {
        return Err(err_rej("Trailing data after git config section header."));
    }
    let inner = rest[..end].trim();
    if inner.is_empty() {
        return Err(err_rej("Empty git config section header."));
    }
    let (sec_raw, sub) = if let Some(q_start) = inner.find('"') {
        let sec = inner[..q_start].trim();
        let after = inner[q_start + 1..]
            .strip_suffix('"')
            .ok_or_else(|| err_rej("Malformed git config subsection."))?;
        (sec, Some(unescape_config_str(after)?))
    } else if let Some((sec, sub)) = inner.split_once('.') {
        (sec.trim(), Some(sub.trim().to_owned()))
    } else {
        (inner, None)
    };
    if sec_raw.is_empty()
        || !sec_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(err_rej("Invalid git config section name; failing closed."));
    }
    Ok((sec_raw.to_ascii_lowercase(), sub))
}

fn parse_config_entry(line: &str) -> Result<(String, Option<String>), LocalCliError> {
    let (raw_key, raw_val) = match line.split_once('=') {
        Some((k, v)) => (k.trim(), Some(v.trim())),
        None => (line.trim(), None),
    };
    if raw_key.is_empty()
        || !raw_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(err_rej("Invalid git config key; failing closed."));
    }
    let value = match raw_val {
        None => None,
        Some(v) => Some(unescape_config_value(v)?),
    };
    Ok((raw_key.to_ascii_lowercase(), value))
}

fn find_unquoted_char(s: &str, needle: char) -> Option<usize> {
    let mut in_quotes = false;
    let mut escape = false;
    for (idx, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '"' => in_quotes = !in_quotes,
            c if c == needle && !in_quotes => return Some(idx),
            _ => {}
        }
    }
    None
}

fn unescape_config_str(s: &str) -> Result<String, LocalCliError> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(ch) = it.next() {
        if ch == '\\' {
            match it.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                _ => return Err(err_rej("Invalid escape in git config; failing closed.")),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn unescape_config_value(s: &str) -> Result<String, LocalCliError> {
    let mut out = String::with_capacity(s.len());
    let mut in_quotes = false;
    let mut it = s.chars();
    while let Some(ch) = it.next() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '\\' => match it.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                _ => {
                    return Err(err_rej(
                        "Invalid escape in git config value; failing closed.",
                    ));
                }
            },
            c => out.push(c),
        }
    }
    if in_quotes {
        return Err(err_rej(
            "Unclosed quote in git config value; failing closed.",
        ));
    }
    Ok(out)
}
