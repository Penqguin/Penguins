use std::path::{Path, PathBuf};

const MAX_SOURCE_LINES: usize = 1_000;

fn collect_sources(path: &Path, sources: &mut Vec<PathBuf>) {
    let kind = path.symlink_metadata().unwrap().file_type();
    if kind.is_dir() {
        for entry in path.read_dir().unwrap() {
            collect_sources(&entry.unwrap().path(), sources);
        }
    } else if kind.is_file()
        && matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("rs" | "sh")
        )
    {
        sources.push(path.to_owned());
    }
}

#[test]
fn hand_authored_source_files_fit_the_line_limit() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // Cargo.lock and build outputs are generated and sit outside these source paths.
    let mut sources = Vec::new();
    for path in ["src", "tests", "install", "install.sh"] {
        collect_sources(&root.join(path), &mut sources);
    }
    sources.sort();
    let oversized = sources
        .into_iter()
        .filter_map(|path| {
            let lines = std::fs::read_to_string(&path).unwrap().lines().count();
            let relative = path.strip_prefix(root).unwrap();
            (lines > MAX_SOURCE_LINES).then(|| format!("{} ({lines} lines)", relative.display()))
        })
        .collect::<Vec<_>>();
    assert!(
        oversized.is_empty(),
        "Source files over {MAX_SOURCE_LINES} lines:\n{}",
        oversized.join("\n")
    );
}
