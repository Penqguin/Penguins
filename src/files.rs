//! Workspace file indexing for `@path` fuzzy mentions and compact path formatting helpers.
//!
//! Ignores build/VCS noise directories (`.git`, `target`, `node_modules`, etc.) and ranks
//! exact/prefix/substring/subsequence matches deterministically.

use std::path::{Path, PathBuf};

/// Resolves and validates a user-supplied project directory path.
///
/// Supports spaces, leading `~` / `~/`, and relative paths (resolved against `base_dir`, or
/// the current working directory when `base_dir` is `None`). Matching outer single or double
/// quotes are stripped when the literal quoted string does not exist. Returns the canonical
/// UTF-8 absolute path for an existing directory.
pub fn resolve_project_directory(
    raw_path: &str,
    base_dir: Option<&Path>,
) -> Result<String, String> {
    // Canonical paths travel through multiple validation layers. A trailing
    // space can distinguish two sibling directories.
    let trimmed = if Path::new(raw_path).is_absolute() {
        raw_path
    } else {
        raw_path.trim()
    };
    if trimmed.is_empty() {
        return Err("Project path cannot be empty.".into());
    }
    let literal = expand_project_path(trimmed, base_dir);
    let candidate = match &literal {
        Ok(path) if path.exists() || unquoted_slice(trimmed).is_none() => path.clone(),
        _ => {
            if let Some(inner) = unquoted_slice(trimmed) {
                if inner.is_empty() {
                    return Err("Project path cannot be empty.".into());
                }
                expand_project_path(inner, base_dir)?
            } else {
                literal?
            }
        }
    };
    let metadata = std::fs::metadata(&candidate).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            format!("Directory does not exist: {}", candidate.display())
        }
        _ => format!("Cannot access directory {}: {err}", candidate.display()),
    })?;
    if !metadata.is_dir() {
        return Err(format!("Not a directory: {}", candidate.display()));
    }
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|err| format!("Cannot resolve directory {}: {err}", candidate.display()))?;
    if !canonical.is_dir() {
        return Err(format!("Not a directory: {}", canonical.display()));
    }
    canonical
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("Directory path is not valid UTF-8: {}", canonical.display()))
}

fn unquoted_slice(value: &str) -> Option<&str> {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        Some(&value[1..value.len() - 1])
    } else {
        None
    }
}

fn expand_project_path(input: &str, base_dir: Option<&Path>) -> Result<PathBuf, String> {
    let expanded = if input == "~" {
        home_dir()?
    } else if let Some(rest) = input.strip_prefix("~/") {
        home_dir()?.join(rest.trim_start_matches('/'))
    } else if input.starts_with('~') {
        return Err(format!(
            "Unsupported home prefix in `{input}`; use `~/` or an absolute path."
        ));
    } else {
        PathBuf::from(input)
    };
    if expanded.is_absolute() {
        Ok(expanded)
    } else {
        let base = match base_dir {
            Some(dir) => dir.to_path_buf(),
            None => std::env::current_dir().map_err(|err| {
                format!("Could not resolve relative path `{input}`: current directory is unavailable ({err}).")
            })?,
        };
        Ok(base.join(expanded))
    }
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "Could not determine home directory ($HOME is not set).".into())
}

/// Returns `true` when two directory paths refer to the same directory after trimming
/// trailing slashes and canonicalizing existing paths (handling symlinks such as macOS
/// `/var` vs `/private/var`).
pub fn paths_refer_to_same_dir(a: &str, b: &str) -> bool {
    fn trim_root(path: &str) -> &str {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() && !path.is_empty() {
            "/"
        } else {
            trimmed
        }
    }
    let clean_a = trim_root(a);
    let clean_b = trim_root(b);
    if clean_a.is_empty() || clean_b.is_empty() {
        return false;
    }
    if clean_a == clean_b {
        return true;
    }
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(ca), Ok(cb)) if ca == cb
    )
}

/// Replaces a leading `$HOME` prefix with `~` for compact display in headers and pickers.
pub fn shorten_path(path: &str) -> String {
    if let Some(home) = std::env::home_dir()
        && let Some(home_str) = home.to_str()
        && let Some(rest) = path.strip_prefix(home_str)
    {
        if rest.is_empty() {
            return "~".to_owned();
        }
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    path.to_owned()
}

/// Formats `path` relative to `project_root` when inside it, falling back to [`shorten_path`].
pub fn relative_path(path: &str, project_root: &str) -> String {
    let clean_root = project_root.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix(clean_root)
        && let Some(rel) = rest.strip_prefix('/')
    {
        return rel.to_owned();
    }
    shorten_path(path)
}

const MAX_FILES: usize = 3000;
const MAX_DEPTH: usize = 8;

pub struct FileIndex {
    root: String,
    files: Vec<String>,
    loaded: bool,
}

impl FileIndex {
    pub fn new(root: String) -> Self {
        Self {
            root,
            files: Vec::new(),
            loaded: false,
        }
    }

    pub fn set_root(&mut self, root: String) {
        if self.root != root {
            self.root = root;
            self.files.clear();
            self.loaded = false;
        }
    }

    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        if !self.loaded {
            self.scan();
            self.loaded = true;
        }
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.files.iter().take(limit).cloned().collect();
        }
        let mut scored: Vec<(u8, usize, &str)> = self
            .files
            .iter()
            .filter_map(|path| {
                score_match(path, &needle).map(|rank| (rank, path.len(), path.as_str()))
            })
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, path)| path.to_owned())
            .collect()
    }

    fn scan(&mut self) {
        self.files.clear();
        let root = Path::new(&self.root);
        if !root.is_dir() {
            return;
        }
        walk(root, root, 0, &mut self.files);
        self.files.sort();
    }
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= MAX_FILES {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if is_ignored_dir(name) {
                continue;
            }
            walk(root, &path, depth + 1, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(rel_str) = rel.to_str()
        {
            out.push(rel_str.to_owned());
        }
    }
}

fn is_ignored_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "target" | "node_modules" | "dist" | "build" | "__pycache__"
        )
}

fn score_match(path: &str, needle: &str) -> Option<u8> {
    if needle.is_empty() {
        return Some(0);
    }
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if file_name.starts_with(needle) {
        return Some(0);
    }
    if file_name.contains(needle) {
        return Some(1);
    }
    if lower.contains(needle) {
        return Some(2);
    }
    is_subsequence(&lower, needle).then_some(3)
}

fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}
