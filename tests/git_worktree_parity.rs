use penguins::env::local_cli::desktop::{
    DesktopGitConfig, DesktopGitQuery, HubProjectRef, TrustedProjectRoot, run_local_git_query,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-worktree-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn query(root: &Path) -> Result<(), penguins::env::local_cli::LocalCliError> {
    let path = root.to_str().unwrap();
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "test",
        [HubProjectRef {
            id: "test",
            workspace_root: path,
            archived: false,
        }],
    )?;
    run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "test".into(),
        },
        &DesktopGitConfig::default(),
    )
    .map(|_| ())
}

#[test]
fn linked_worktree_uses_shared_config_and_validates_optional_config() {
    let temp = TempDir::new();
    let repo = temp.0.join("repo");
    let linked = temp.0.join("linked");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "linked-test",
            linked.to_str().unwrap(),
        ],
    );
    query(&linked).unwrap();

    let dot_git = fs::read_to_string(linked.join(".git")).unwrap();
    let gitdir = Path::new(dot_git.trim().strip_prefix("gitdir: ").unwrap());
    fs::write(gitdir.join("config"), "[include]\n path = unsafe\n").unwrap();
    assert!(query(&linked).is_err());
    fs::remove_file(gitdir.join("config")).unwrap();
    fs::write(repo.join(".git/config"), "[include]\n path = unsafe\n").unwrap();
    assert!(query(&linked).is_err());
}

#[test]
fn unicode_environment_key_does_not_panic() {
    const CHILD: &str = "PENGUINS_UNICODE_GIT_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let temp = TempDir::new();
        git(&temp.0, &["init"]);
        query(&temp.0).unwrap();
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "unicode_environment_key_does_not_panic"])
        .env(CHILD, "1")
        .env("abcé", "value")
        .status()
        .unwrap();
    assert!(status.success());
}
