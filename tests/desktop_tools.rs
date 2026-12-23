//! Integrated tests for `penguins::env::local_cli::desktop` (L5, ADR-0016).
//!
//! Exercises every git operation exclusively against temporary repositories created
//! under `std::env::temp_dir()`.

use penguins::env::local_cli::desktop::{
    DesktopGitConfig, DesktopGitDiffScope, DesktopGitQuery, DesktopGitReport, DesktopOperation,
    DesktopOperationResult, HubProjectRef, ThemeTarget, TrustedProjectRoot, build_safe_git_args,
    decode_desktop_operation_output, decode_desktop_status_output, decode_theme_show_output,
    parse_git_branches_output, parse_git_status_porcelain_v2_z, probe_desktop_help,
    redact_sensitive_text, run_local_git_query, sanitize_bounded_line, sanitize_bounded_text,
    validate_browser_url, validate_git_relative_path, validate_theme_id,
};
use penguins::env::local_cli::{LocalCliError, LocalCliOpKind};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("penguins-desktop-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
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

fn run_git_setup(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Penguins Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Penguins Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn git setup");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_fixture_repo(prefix: &str) -> TempDir {
    let temp = TempDir::new(prefix);
    run_git_setup(temp.path(), &["init", "-b", "main"]);
    fs::write(temp.path().join("README.md"), "hello\nworld\n").expect("write readme");
    run_git_setup(temp.path(), &["add", "README.md"]);
    run_git_setup(temp.path(), &["commit", "-m", "initial"]);
    temp
}

#[test]
fn browser_url_validation_accepts_only_safe_http_and_https() {
    for ok in [
        "https://example.com",
        "http://localhost:3000/path?q=1#frag",
        "https://[::1]:8443/status",
        "https://[::ffff:192.0.2.1]/",
        "https://my-app.local/",
        "HTTP://127.0.0.1:8080/",
    ] {
        assert_eq!(validate_browser_url(ok).unwrap(), ok);
    }

    for bad in [
        "",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "ftp://example.com/file",
        "ssh://host/repo",
        "//example.com",
        "example.com",
        "https://",
        "https:///missing-host",
        "https://user:pass@example.com/secret",
        "https://example.com:0/",
        "https://example.com:080/",
        "https://example.com:/",
        "https://example.com:99999/",
        "https://example.com:abc/",
        "https://[::1/bad",
        "https://[abc]/",
        "https://[::1::2]/",
        "https://[1:2:3:4:5:6:7:8:9]/",
        "https://[fe80::1%25en0]/",
        "https://%zz/",
        "https://example%2ecom/",
        "https://999.999.999.999/",
        "https://127.0.0.1.5/",
        "https://01.02.03.04/",
        "https://2130706433/",
        "https://.example.com/",
        "https://example..com/",
        "https://-bad.example.com/",
        "https://bad-.example.com/",
        "https://bad_host.example.com/",
        "https://foo[bar]/",
        "https://example.com/has space",
        "https://example.com/\nnewline",
        "https://example.com/back\\slash",
        "-https://example.com",
        "--flag",
    ] {
        assert!(
            matches!(
                validate_browser_url(bad),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected URL `{bad}` to be rejected"
        );
    }

    let huge = format!("https://example.com/{}", "a".repeat(5_000));
    assert!(matches!(
        validate_browser_url(&huge),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn side_effecting_desktop_operations_require_confirmation_before_argv() {
    let open = DesktopOperation::parse_browser_open("https://example.com/docs").unwrap();
    assert!(open.requires_confirmation());
    assert!(!open.is_confirmed());
    assert!(matches!(open.kind(), LocalCliOpKind::Mutating { .. }));
    assert!(open.include_base_dir());
    assert!(open.validate_inputs().is_ok());
    assert!(matches!(
        open.validate(),
        Err(LocalCliError::Rejected { .. })
    ));
    assert!(matches!(open.args(), Err(LocalCliError::Rejected { .. })));
    let confirm = open.confirmation().expect("confirmation required");
    assert_eq!(confirm.action, "browser open");
    assert!(confirm.target.contains("https://example.com/docs"));

    let confirmed_open = open.confirm();
    assert_eq!(
        confirmed_open.args().unwrap(),
        vec!["browser", "open", "https://example.com/docs"]
    );

    let theme_set = DesktopOperation::parse_theme_cli_args("set nightfall").unwrap();
    assert!(theme_set.requires_confirmation());
    assert!(matches!(
        theme_set.args(),
        Err(LocalCliError::Rejected { .. })
    ));
    assert_eq!(
        theme_set.confirm().args().unwrap(),
        vec!["theme", "set", "nightfall"]
    );

    let theme_file =
        DesktopOperation::parse_theme_cli_args("set themes/custom.json --id custom_1").unwrap();
    assert_eq!(
        theme_file.confirm().args().unwrap(),
        vec!["theme", "set", "--id", "custom_1", "themes/custom.json"]
    );

    let theme_clear = DesktopOperation::parse_theme_cli_args("clear").unwrap();
    assert!(theme_clear.requires_confirmation());
    assert!(matches!(
        theme_clear.args(),
        Err(LocalCliError::Rejected { .. })
    ));
    assert_eq!(
        theme_clear.confirm().args().unwrap(),
        vec!["theme", "clear"]
    );

    // Read-only operations need no confirmation.
    let status = DesktopOperation::Status;
    assert!(!status.requires_confirmation());
    assert_eq!(status.kind(), LocalCliOpKind::ReadOnly);
    assert_eq!(status.args().unwrap(), vec!["status", "--json"]);

    let theme_show = DesktopOperation::parse_theme_cli_args("").unwrap();
    assert_eq!(theme_show, DesktopOperation::ThemeShow);
    assert!(!theme_show.requires_confirmation());
    assert_eq!(theme_show.args().unwrap(), vec!["theme", "show"]);

    // Deserialized JSON defaults `confirmed` to false (cannot bypass confirmation).
    let raw_json = r#"{"op":"browser_open","args":{"url":"https://example.com"}}"#;
    let parsed: DesktopOperation = serde_json::from_str(raw_json).unwrap();
    assert!(!parsed.is_confirmed());
    assert!(parsed.args().is_err());

    // Unsupported operations fail explicitly.
    assert!(matches!(
        DesktopOperation::reject_browser_setup(),
        LocalCliError::Unsupported { .. }
    ));
    assert!(matches!(
        DesktopOperation::reject_settings_mutation(),
        LocalCliError::Unsupported { .. }
    ));
}

#[test]
fn theme_validation_rejects_flags_traversal_and_bad_targets() {
    for ok in ["nightfall", "solarized-dark", "my_theme.v2"] {
        assert_eq!(validate_theme_id(ok).unwrap(), ok);
    }
    for bad in ["", "-dark", ".hidden", "a..b", "a/b", "a b", "bad\nid"] {
        assert!(
            matches!(
                validate_theme_id(bad),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected theme id `{bad}` to fail"
        );
    }
    for bad_cmd in [
        "unknown",
        "show extra",
        "clear extra",
        "set",
        "set --evil foo",
        "set --id",
        "set themes/notjson.txt",
        "set --id ../bad themes/ok.json",
        "set a b",
    ] {
        assert!(
            matches!(
                DesktopOperation::parse_theme_cli_args(bad_cmd),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected theme command `{bad_cmd}` to fail"
        );
    }

    let file_op = DesktopOperation::ThemeSet {
        target: ThemeTarget::File {
            path: "-evil.json".into(),
            id: None,
        },
        confirmed: true,
    };
    assert!(matches!(
        file_op.args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn status_and_theme_outputs_are_allowlisted_sanitized_and_bounded() {
    let payload = br#"{
        "service": {
            "supported": true,
            "installed": true,
            "installedVersion": "0.1.18\u001b[31m",
            "otherBaseDir": "/tmp/other\nbearer super-secret-value"
        },
        "connect": { "enabled": true, "token": "should-be-dropped" },
        "lan": { "enabled": false },
        "pairingToken": "should-never-surface"
    }"#;
    let status = decode_desktop_status_output(payload, 4096, Some("explicit-secret")).unwrap();
    let svc = status.status.service.as_ref().unwrap();
    assert!(svc.supported);
    assert!(svc.installed);
    assert_eq!(svc.installed_version.as_deref(), Some("0.1.18"));
    let other_dir = svc.other_base_dir.as_deref().unwrap();
    assert!(!other_dir.contains("super-secret-value"));
    assert!(other_dir.contains("[REDACTED]"));
    assert!(!other_dir.contains('\x1b'));
    assert_eq!(status.status.connect_enabled, Some(true));
    assert_eq!(status.status.lan_enabled, Some(false));
    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains("should-be-dropped"));
    assert!(!serialized.contains("should-never-surface"));

    assert!(matches!(
        decode_desktop_status_output(payload, 10, None),
        Err(LocalCliError::OutputTooLarge { limit_bytes: 10 })
    ));

    let theme_out = b"\x1b[32mcurrent: nightfall\x1b[0m\ntoken=topsecret\nline3\nline4\n";
    let theme_report = decode_theme_show_output(theme_out, 64, 2, Some("topsecret"));
    assert!(theme_report.truncated);
    assert!(!theme_report.text.contains('\x1b'));
    assert!(!theme_report.text.contains("topsecret"));
    assert!(theme_report.text.contains("[REDACTED]"));

    let op_res = decode_desktop_operation_output(
        &DesktopOperation::parse_browser_open("https://example.com")
            .unwrap()
            .confirm(),
        b"",
        1024,
        None,
    )
    .unwrap();
    assert!(matches!(op_res, DesktopOperationResult::Accepted { .. }));

    let cleaned_line = sanitize_bounded_line(
        "https://alice:hunter2@host/api?api_key=xyz123\x1b]0;title\x07",
        200,
        None,
    );
    assert!(!cleaned_line.contains("hunter2"));
    assert!(!cleaned_line.contains("xyz123"));
    assert!(!cleaned_line.contains('\x1b'));
    assert!(cleaned_line.contains("[REDACTED]"));

    let bounded = sanitize_bounded_text("one\ntwo\nthree\nfour", 100, 2, None);
    assert!(bounded.truncated);
    assert!(bounded.text.contains("one\ntwo"));
    assert!(bounded.text.contains("[truncated]"));
}

#[test]
fn help_probe_tracks_installed_cli_surface_without_settings_or_browser_setup() {
    let top = "\
SUBCOMMANDS
  browser        Open pages in T3's browser
  status         Show service setup
  theme          Inspect and set theme
";
    let browser = "\
SUBCOMMANDS
  setup    Set up this Linux host
  open     Open a URL
";
    let theme = "\
SUBCOMMANDS
  set      Set theme
  clear    Clear theme
  show     Show theme
";
    let probe = probe_desktop_help(top, Some(browser), Some(theme));
    assert!(probe.status_read);
    assert!(probe.browser_open);
    assert!(probe.theme_show);
    assert!(probe.theme_set);
    assert!(probe.theme_clear);
    assert!(!probe.settings_cli);
}

#[test]
fn trusted_hub_resolution_blocks_unknown_archived_and_relative_roots() {
    let repo = init_fixture_repo("hub-resolve");
    let root_str = repo.path().to_str().unwrap();
    let projects = [
        HubProjectRef {
            id: "proj-active",
            workspace_root: root_str,
            archived: false,
        },
        HubProjectRef {
            id: "proj-archived",
            workspace_root: root_str,
            archived: true,
        },
        HubProjectRef {
            id: "proj-relative",
            workspace_root: "relative/path",
            archived: false,
        },
    ];

    let resolved = TrustedProjectRoot::resolve_from_hub("proj-active", projects).unwrap();
    assert_eq!(resolved.project_id(), "proj-active");
    assert_eq!(resolved.path(), fs::canonicalize(repo.path()).unwrap());

    assert!(matches!(
        TrustedProjectRoot::resolve_from_hub(root_str, projects),
        Err(LocalCliError::Rejected { .. })
    ));
    assert!(matches!(
        TrustedProjectRoot::resolve_from_hub("proj-archived", projects),
        Err(LocalCliError::Rejected { .. })
    ));
    assert!(matches!(
        TrustedProjectRoot::resolve_from_hub("proj-relative", projects),
        Err(LocalCliError::Rejected { .. })
    ));
    assert!(matches!(
        TrustedProjectRoot::resolve_from_hub("", projects),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn redaction_handles_utf8_and_strips_ansi_before_redacting() {
    let utf8_redacted = redact_sensitive_text("étoken=secret", None);
    assert!(!utf8_redacted.contains("secret"));
    assert!(utf8_redacted.contains("[REDACTED]"));

    let utf8_line = sanitize_bounded_line("étoken=secret", 100, None);
    assert!(!utf8_line.contains("secret"));
    assert!(utf8_line.contains("[REDACTED]"));

    let ansi_key = sanitize_bounded_line("to\x1b[31mken=secret", 100, None);
    assert!(!ansi_key.contains("secret"));
    assert!(!ansi_key.contains('\x1b'));
    assert!(ansi_key.contains("[REDACTED]"));

    let ansi_bearer = sanitize_bounded_text("be\x1b[32marer supersecret", 100, 10, None);
    assert!(!ansi_bearer.text.contains("supersecret"));
    assert!(ansi_bearer.text.contains("[REDACTED]"));

    let ansi_explicit = sanitize_bounded_line("my\x1b[0msecret", 100, Some("mysecret"));
    assert!(!ansi_explicit.contains("mysecret"));
    assert!(ansi_explicit.contains("[REDACTED]"));

    let ansi_url = sanitize_bounded_line("https://user\x1b[31m:pass@host/api", 100, None);
    assert!(!ansi_url.contains("pass"));
    assert!(ansi_url.contains("[REDACTED]"));
}

#[test]
fn confirmation_and_accepted_targets_are_never_truncated() {
    let long_url = format!("https://example.com/{}/final-segment", "a".repeat(320));
    let open = DesktopOperation::parse_browser_open(&long_url).unwrap();
    let confirm = open.confirmation().expect("confirmation required");
    assert_eq!(confirm.target, long_url);
    assert!(!confirm.target.ends_with("..."));

    let accepted =
        decode_desktop_operation_output(&open.confirm(), b"", 1024, None).expect("accepted");
    let DesktopOperationResult::Accepted { target, .. } = accepted else {
        panic!("expected accepted result");
    };
    assert_eq!(target, long_url);

    let long_path = format!("themes/{}.json", "x".repeat(310));
    let theme_op =
        DesktopOperation::parse_theme_cli_args(&format!("set {long_path} --id custom_id")).unwrap();
    let theme_confirm = theme_op.confirmation().expect("confirmation required");
    assert_eq!(theme_confirm.target, format!("{long_path} (custom_id)"));
}

#[path = "desktop_tools/git.rs"]
mod git;
