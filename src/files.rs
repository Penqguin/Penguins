use std::path::Path;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_workspace_files_and_ranks_fuzzy_matches() {
        let dir = std::env::temp_dir().join(format!("penguins-files-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        std::fs::write(dir.join("src/ui.rs"), "").unwrap();
        std::fs::write(dir.join("README.md"), "").unwrap();
        std::fs::write(dir.join("target/debug/penguins"), "").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "").unwrap();

        let mut index = FileIndex::new(dir.to_string_lossy().into_owned());
        let all = index.matches("", 10);
        assert_eq!(all, vec!["README.md", "src/main.rs", "src/ui.rs"]);
        assert_eq!(index.matches("ui", 10), vec!["src/ui.rs"]);
        assert_eq!(index.matches("smr", 10), vec!["src/main.rs"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
