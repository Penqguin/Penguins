use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "penguins-installer-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn host_darwin_target() -> Option<&'static str> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    if cfg!(target_arch = "aarch64") {
        Some("aarch64-apple-darwin")
    } else if cfg!(target_arch = "x86_64") {
        Some("x86_64-apple-darwin")
    } else {
        None
    }
}

fn stage_release_fixture(fixture_root: &Path, tag: &str, target: &str, reported_version: &str) {
    stage_with_status(fixture_root, tag, target, reported_version, 0);
}

fn stage_with_status(
    fixture_root: &Path,
    tag: &str,
    target: &str,
    reported_version: &str,
    status: u8,
) {
    let tag_dir = fixture_root.join(tag);
    let bin_dir = fixture_root.join(format!("bin-{tag}-{reported_version}"));
    fs::create_dir_all(&tag_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    write_exec(
        &bin_dir.join("penguins"),
        &format!(
            "#!/bin/sh\nif [ \"${{1:-}}\" = \"--version\" ]; then printf 'penguins %s\\n' '{reported_version}'; exit {status}; fi\nprintf 'run:%s\\n' '{reported_version}'\n"
        ),
    );
    let archive = format!("penguins-{target}.tar.gz");
    let status = Command::new("tar")
        .args(["-C", bin_dir.to_str().unwrap(), "-czf"])
        .arg(tag_dir.join(&archive))
        .arg("penguins")
        .status()
        .unwrap();
    assert!(status.success(), "tar fixture staging failed");

    let sum_out = Command::new("shasum")
        .current_dir(&tag_dir)
        .args(["-a", "256", &archive])
        .output()
        .unwrap();
    assert!(sum_out.status.success(), "shasum fixture failed");
    fs::write(tag_dir.join(format!("{archive}.sha256")), sum_out.stdout).unwrap();
}

fn install_mock_curl(bin_dir: &Path, fixture_root: &Path, latest_tag: &str) {
    let script = format!(
        r#"#!/bin/sh
set -eu
out=""
write_fmt=""
url=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -w) write_fmt="$2"; shift 2 ;;
        -*)
            case "$1" in
                --proto|--proto-redir) shift 2 ;;
                *) shift ;;
            esac
            ;;
        *) url="$1"; shift ;;
    esac
done
case "$url" in
    *"/releases/latest"*)
        if [ "$write_fmt" = "%{{url_effective}}" ]; then
            printf 'https://github.com/Penqguin/Penguins/releases/tag/%s' '{latest_tag}'
        fi
        exit 0
        ;;
    *"/releases/download/"*)
        rel="${{url#*/releases/download/}}"
        src="{root}/$rel"
        [ -f "$src" ] || {{ printf '404 missing fixture: %s\n' "$rel" >&2; exit 22; }}
        cp "$src" "$out"
        exit 0
        ;;
    *)
        printf 'unexpected url: %s\n' "$url" >&2
        exit 1
        ;;
esac
"#,
        root = fixture_root.display()
    );
    write_exec(&bin_dir.join("curl"), &script);
}

#[test]
fn installer_lifecycle_and_failure_recovery_preserve_previous_binary() {
    let Some(target) = host_darwin_target() else {
        // ADR 0013: installer supports macOS targets only until Linux runtime is qualified.
        return;
    };
    let root = temp_dir("lifecycle");
    let fixtures = root.join("fixtures");
    let mock_bin = root.join("mock-bin");
    let install_dir = root.join("install-bin");
    let tmp_dir = root.join("tmp");
    fs::create_dir_all(&mock_bin).unwrap();
    fs::create_dir_all(&tmp_dir).unwrap();

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let install_sh = repo_root.join("install/install.sh");
    let uninstall_sh = repo_root.join("install/uninstall.sh");
    let path_env = format!(
        "{}:{}",
        mock_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let run_sh = |script: &Path, args: &[&str]| {
        Command::new("sh")
            .arg(script)
            .args(args)
            .env("PATH", &path_env)
            .env("PENGUINS_INSTALL_DIR", &install_dir)
            .env("TMPDIR", &tmp_dir)
            .output()
            .unwrap()
    };

    let binary_version = || {
        String::from_utf8(
            Command::new(install_dir.join("penguins"))
                .arg("--version")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned()
    };

    // 1. Fresh install of v0.1.0
    stage_release_fixture(&fixtures, "v0.1.0", target, "0.1.0");
    install_mock_curl(&mock_bin, &fixtures, "v0.1.0");
    let out = run_sh(&install_sh, &[]);
    assert!(
        out.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(binary_version(), "penguins 0.1.0");

    // 2. Corrupt checksum must fail and leave v0.1.0 intact
    stage_release_fixture(&fixtures, "v0.1.1", target, "0.1.1");
    let sum_path = fixtures
        .join("v0.1.1")
        .join(format!("penguins-{target}.tar.gz.sha256"));
    let orig_sum = fs::read_to_string(&sum_path).unwrap();
    fs::write(
        &sum_path,
        format!("0000000000000000000000000000000000000000000000000000000000000000  penguins-{target}.tar.gz\n"),
    )
    .unwrap();
    install_mock_curl(&mock_bin, &fixtures, "v0.1.1");
    let out = run_sh(&install_sh, &["--update"]);
    assert!(!out.status.success(), "corrupt checksum must fail");
    assert_eq!(binary_version(), "penguins 0.1.0");

    // 3. Missing archive must fail and leave v0.1.0 intact
    fs::write(&sum_path, orig_sum).unwrap();
    let archive_path = fixtures
        .join("v0.1.1")
        .join(format!("penguins-{target}.tar.gz"));
    let archive_bytes = fs::read(&archive_path).unwrap();
    fs::remove_file(&archive_path).unwrap();
    let out = run_sh(&install_sh, &["--update"]);
    assert!(!out.status.success(), "missing archive must fail");
    assert_eq!(binary_version(), "penguins 0.1.0");

    // 4. Malformed archive (valid checksum) must fail and leave v0.1.0 intact
    fs::write(&archive_path, b"not a valid tar gz").unwrap();
    let bad_sum = Command::new("shasum")
        .current_dir(fixtures.join("v0.1.1"))
        .args(["-a", "256", &format!("penguins-{target}.tar.gz")])
        .output()
        .unwrap();
    fs::write(&sum_path, bad_sum.stdout).unwrap();
    let out = run_sh(&install_sh, &["--update"]);
    assert!(!out.status.success(), "malformed archive must fail");
    assert_eq!(binary_version(), "penguins 0.1.0");

    // 5. Mismatched binary identity (--version != tag) must fail before atomic rename
    stage_release_fixture(&fixtures, "v0.1.2", target, "9.9.9");
    install_mock_curl(&mock_bin, &fixtures, "v0.1.2");
    let out = run_sh(&install_sh, &["--update"]);
    assert!(!out.status.success(), "mismatched binary version must fail");
    assert_eq!(binary_version(), "penguins 0.1.0");

    stage_with_status(&fixtures, "v0.1.2", target, "0.1.2", 1);
    let out = run_sh(&install_sh, &["--update"]);
    assert!(
        !out.status.success(),
        "failed version probe must reject update"
    );
    assert_eq!(binary_version(), "penguins 0.1.0");

    // 6. Valid update to v0.1.1 succeeds
    fs::write(&archive_path, archive_bytes).unwrap();
    let good_sum = Command::new("shasum")
        .current_dir(fixtures.join("v0.1.1"))
        .args(["-a", "256", &format!("penguins-{target}.tar.gz")])
        .output()
        .unwrap();
    fs::write(&sum_path, good_sum.stdout).unwrap();
    install_mock_curl(&mock_bin, &fixtures, "v0.1.1");
    let out = run_sh(&install_sh, &["--update"]);
    assert!(
        out.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(binary_version(), "penguins 0.1.1");

    // 7. Already up to date is a clean no-op
    let out = run_sh(&install_sh, &["--update"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("already up to date"));

    // 8. Uninstall removes binary cleanly
    let out = run_sh(&uninstall_sh, &[]);
    assert!(out.status.success());
    assert!(!install_dir.join("penguins").exists());

    let _ = fs::remove_dir_all(&root);
}
