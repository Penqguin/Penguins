use super::*;

#[test]
fn git_args_disable_pager_external_diff_textconv_and_validate_paths() {
    let repo = init_fixture_repo("git-args");
    let root_str = repo.path().to_str().unwrap();
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-1",
        [HubProjectRef {
            id: "proj-1",
            workspace_root: root_str,
            archived: false,
        }],
    )
    .unwrap();

    let diff_q = DesktopGitQuery::Diff {
        project_id: "proj-1".into(),
        scope: DesktopGitDiffScope::Staged,
        path: Some("src/main.rs".into()),
        stat_only: true,
    };
    let args = build_safe_git_args(&trusted, &diff_q).unwrap();
    assert!(args.contains(&"--no-pager".to_owned()));
    assert!(args.contains(&"core.pager=cat".to_owned()));
    assert!(args.contains(&"core.fsmonitor=false".to_owned()));
    assert!(args.contains(&"diff.external=".to_owned()));
    assert!(args.contains(&"--no-ext-diff".to_owned()));
    assert!(args.contains(&"--no-textconv".to_owned()));
    assert!(args.contains(&"--no-color".to_owned()));
    assert!(args.contains(&"--staged".to_owned()));
    assert!(args.contains(&"--stat".to_owned()));
    assert!(args.ends_with(&["--".to_owned(), "src/main.rs".to_owned()]));

    // Mismatched project_id rejected.
    let wrong_q = DesktopGitQuery::Status {
        project_id: "other-proj".into(),
    };
    assert!(matches!(
        build_safe_git_args(&trusted, &wrong_q),
        Err(LocalCliError::Rejected { .. })
    ));

    for bad_path in [
        "",
        "-p",
        ":(top)README.md",
        "/etc/passwd",
        "../outside",
        "a/../../b",
        "a\\b",
        "a\nb",
    ] {
        assert!(
            matches!(
                validate_git_relative_path(bad_path),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected git path `{bad_path}` to be rejected"
        );
    }
}

#[test]
fn git_parsers_decode_porcelain_v2_and_branches_safely() {
    let status_raw = b"# branch.oid 1234567\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\x001 M. N... 100644 100644 100644 aaa bbb src/a.rs\x002 R. N... 100644 100644 100644 ccc ddd R100 new.rs\0old.rs\0? untracked\x1b[31m.txt\0";
    let status = parse_git_status_porcelain_v2_z("proj-1", status_raw, 2);
    assert!(!status.clean);
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert_eq!(status.upstream.as_deref(), Some("origin/main"));
    assert_eq!(status.ahead, Some(2));
    assert_eq!(status.behind, Some(1));
    assert!(status.truncated);
    assert_eq!(status.entries.len(), 2);
    assert_eq!(status.entries[0].code, "M.");
    assert_eq!(status.entries[0].path, "src/a.rs");
    assert_eq!(status.entries[1].code, "R.");
    assert_eq!(status.entries[1].path, "new.rs");
    assert_eq!(status.entries[1].orig_path.as_deref(), Some("old.rs"));

    let branches_raw = b"*\0main\0refs/heads/main\0origin/main\0abcdef1\n \0origin/main\0refs/remotes/origin/main\0\0abcdef1\n";
    let branches = parse_git_branches_output("proj-1", branches_raw, 10);
    assert!(!branches.truncated);
    assert_eq!(branches.branches.len(), 2);
    assert!(branches.branches[0].is_head);
    assert!(!branches.branches[0].is_remote);
    assert_eq!(
        branches.branches[0].upstream.as_deref(),
        Some("origin/main")
    );
    assert!(branches.branches[1].is_remote);
}

#[test]
fn run_local_git_query_ignores_external_diff_and_pager_in_isolated_repo() {
    let repo = init_fixture_repo("git-live");
    let marker = repo.path().join("external-diff-ran");
    let evil_script = repo.path().join("evil-diff.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &evil_script,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&evil_script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&evil_script, perms).unwrap();
    }
    run_git_setup(
        repo.path(),
        &["config", "diff.external", evil_script.to_str().unwrap()],
    );
    run_git_setup(repo.path(), &["config", "core.pager", "false"]);
    fs::write(repo.path().join("README.md"), "hello\nchanged\n").unwrap();
    fs::write(repo.path().join("notes.txt"), "untracked\n").unwrap();

    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-live",
        [HubProjectRef {
            id: "proj-live",
            workspace_root: repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    let cfg = DesktopGitConfig {
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
        max_diff_lines: 200,
        max_entries: 50,
        ..Default::default()
    };

    let DesktopGitReport::Status(status) = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-live".into(),
        },
        &cfg,
    )
    .unwrap() else {
        panic!("expected status report");
    };
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(!status.clean);
    assert!(status.entries.iter().any(|e| e.path == "README.md"));
    assert!(status.entries.iter().any(|e| e.path == "notes.txt"));

    let DesktopGitReport::Diff(diff) = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Diff {
            project_id: "proj-live".into(),
            scope: DesktopGitDiffScope::WorkingTree,
            path: Some("README.md".into()),
            stat_only: false,
        },
        &cfg,
    )
    .unwrap() else {
        panic!("expected diff report");
    };
    assert!(!marker.exists(), "external diff helper must never run");
    assert!(diff.text.contains("-world"));
    assert!(diff.text.contains("+changed"));

    let DesktopGitReport::Branches(branches) = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Branches {
            project_id: "proj-live".into(),
        },
        &cfg,
    )
    .unwrap() else {
        panic!("expected branches report");
    };
    assert!(
        branches
            .branches
            .iter()
            .any(|b| b.name == "main" && b.is_head)
    );
}

#[cfg(unix)]
#[test]
fn run_local_git_query_enforces_timeout_output_cap_and_sanitized_errors() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_fixture_repo("git-guards");
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-guard",
        [HubProjectRef {
            id: "proj-guard",
            workspace_root: repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();

    let make_script = |name: &str, body: &str| {
        let path = repo.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    };

    let slow = make_script("slow-git.sh", "sleep 2");
    let slow_res = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-guard".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(slow),
            timeout: Duration::from_millis(80),
            ..Default::default()
        },
    );
    assert!(matches!(slow_res, Err(LocalCliError::Unconfirmed { .. })));

    let noisy = make_script(
        "noisy-git.sh",
        "awk 'BEGIN { for (i=0; i<4000; i++) print \"+line\" i }'",
    );
    let status_cap = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-guard".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(noisy.clone()),
            max_output_bytes: 256,
            ..Default::default()
        },
    );
    assert!(matches!(
        status_cap,
        Err(LocalCliError::OutputTooLarge { limit_bytes: 256 })
    ));

    let DesktopGitReport::Diff(diff_trunc) = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Diff {
            project_id: "proj-guard".into(),
            scope: DesktopGitDiffScope::WorkingTree,
            path: None,
            stat_only: false,
        },
        &DesktopGitConfig {
            git_binary: Some(noisy),
            max_output_bytes: 256,
            max_diff_lines: 20,
            ..Default::default()
        },
    )
    .unwrap() else {
        panic!("expected diff report");
    };
    assert!(diff_trunc.truncated);
    assert!(diff_trunc.text.contains("[truncated]"));

    let fail_script = make_script(
        "fail-git.sh",
        "printf '\\033[31mfatal: Bearer leaked-secret\\033[0m\\n' >&2; exit 2",
    );
    let err = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Branches {
            project_id: "proj-guard".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(fail_script),
            ..Default::default()
        },
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(
        err,
        LocalCliError::Rejected {
            exit_code: Some(2),
            ..
        }
    ));
    assert!(!msg.contains("leaked-secret"));
    assert!(!msg.contains('\x1b'));
    assert!(msg.contains("[REDACTED]"));
}

#[test]
fn git_rejects_ancestor_repo_discovery() {
    let parent = init_fixture_repo("git-ancestor");
    let sub = parent.path().join("nested");
    fs::create_dir_all(&sub).unwrap();
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-sub",
        [HubProjectRef {
            id: "proj-sub",
            workspace_root: sub.to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    let query = DesktopGitQuery::Status {
        project_id: "proj-sub".into(),
    };
    assert!(matches!(
        build_safe_git_args(&trusted, &query),
        Err(LocalCliError::Rejected { .. })
    ));
    assert!(matches!(
        run_local_git_query(&trusted, &query, &DesktopGitConfig::default()),
        Err(LocalCliError::Rejected { .. })
    ));
}

#[cfg(unix)]
#[test]
fn git_suppresses_configured_filters_and_helpers_in_repo() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_fixture_repo("git-filters");
    let marker = repo.path().join("helper-ran");
    let evil = repo.path().join("evil-helper.sh");
    fs::write(
        &evil,
        format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    let mut perms = fs::metadata(&evil).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&evil, perms).unwrap();
    let evil_str = evil.to_str().unwrap();

    fs::write(
        repo.path().join(".gitattributes"),
        "*.dat filter=evil diff=evil\n",
    )
    .unwrap();
    fs::write(repo.path().join("a.dat"), "one\n").unwrap();
    run_git_setup(repo.path(), &["add", ".gitattributes", "a.dat"]);
    run_git_setup(repo.path(), &["commit", "-m", "add dat"]);
    fs::write(repo.path().join("a.dat"), "two\n").unwrap();

    for cfg_args in [
        &["config", "filter.evil.clean", evil_str][..],
        &["config", "filter.evil.process", evil_str][..],
        &["config", "filter.evil.required", "true"][..],
        &["config", "diff.evil.textconv", evil_str][..],
        &["config", "diff.evil.command", evil_str][..],
        &["config", "core.fsmonitor", evil_str][..],
        &["config", "core.sshCommand", evil_str][..],
        &["config", "credential.helper", evil_str][..],
        &["config", "protocol.file.allow", "always"][..],
    ] {
        run_git_setup(repo.path(), cfg_args);
    }

    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-f",
        [HubProjectRef {
            id: "proj-f",
            workspace_root: repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    let cfg = DesktopGitConfig::default();

    let args = build_safe_git_args(
        &trusted,
        &DesktopGitQuery::Diff {
            project_id: "proj-f".into(),
            scope: DesktopGitDiffScope::WorkingTree,
            path: None,
            stat_only: false,
        },
    )
    .unwrap();
    assert!(args.contains(&"filter.evil.clean=".to_owned()));
    assert!(args.contains(&"filter.evil.process=".to_owned()));
    assert!(args.contains(&"protocol.allow=never".to_owned()));
    assert!(args.contains(&"protocol.file.allow=never".to_owned()));

    let status = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-f".into(),
        },
        &cfg,
    )
    .unwrap();
    assert!(matches!(status, DesktopGitReport::Status(_)));
    let diff = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Diff {
            project_id: "proj-f".into(),
            scope: DesktopGitDiffScope::WorkingTree,
            path: Some("a.dat".into()),
            stat_only: false,
        },
        &cfg,
    )
    .unwrap();
    assert!(matches!(diff, DesktopGitReport::Diff(_)));
    assert!(!marker.exists(), "configured filter/helper must never run");
}

#[cfg(unix)]
#[test]
fn git_isolates_inherited_git_env() {
    if std::env::var_os("PENGUINS_TEST_POISON_ENV_CHILD").is_some() {
        use std::os::unix::fs::PermissionsExt;
        let repo = TempDir::new("git-env-child");
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        fs::write(repo.path().join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        let probe = repo.path().join("env-probe.sh");
        fs::write(&probe, "#!/bin/sh\nenv | grep -i '^GIT_' || true\n").unwrap();
        let mut perms = fs::metadata(&probe).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&probe, perms).unwrap();
        let trusted = TrustedProjectRoot::resolve_from_hub(
            "proj-env",
            [HubProjectRef {
                id: "proj-env",
                workspace_root: repo.path().to_str().unwrap(),
                archived: false,
            }],
        )
        .unwrap();
        let DesktopGitReport::Diff(out) = run_local_git_query(
            &trusted,
            &DesktopGitQuery::Diff {
                project_id: "proj-env".into(),
                scope: DesktopGitDiffScope::WorkingTree,
                path: None,
                stat_only: false,
            },
            &DesktopGitConfig {
                git_binary: Some(probe),
                ..Default::default()
            },
        )
        .unwrap() else {
            panic!("expected diff output");
        };
        for banned in [
            "GIT_DIR=",
            "GIT_WORK_TREE=",
            "GIT_CONFIG_COUNT=",
            "GIT_CONFIG_KEY_0=",
        ] {
            assert!(!out.text.contains(banned), "leaked {banned}: {}", out.text);
        }
        for required in [
            "GIT_NO_LAZY_FETCH=1",
            "GIT_CEILING_DIRECTORIES=",
            "GIT_CONFIG_GLOBAL=",
        ] {
            assert!(
                out.text.contains(required),
                "missing {required}: {}",
                out.text
            );
        }
        println!("PENGUINS_GIT_ENV_PROBE_COMPLETED");
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "git::git_isolates_inherited_git_env",
            "--nocapture",
        ])
        .env("PENGUINS_TEST_POISON_ENV_CHILD", "1")
        .env("GIT_DIR", "/nonexistent/gitdir")
        .env("GIT_WORK_TREE", "/nonexistent/worktree")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "diff.external")
        .env("GIT_CONFIG_VALUE_0", "/evil")
        .output()
        .expect("spawn child test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "poisoned env child test failed: {stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("PENGUINS_GIT_ENV_PROBE_COMPLETED"),
        "child test did not run: {stdout}"
    );
    print!("{stdout}");
}

#[test]
fn git_fails_closed_on_partial_clone_and_unsafe_config() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("ext-partial", &[("extensions.partialClone", "origin")]),
        ("promisor", &[("remote.origin.promisor", "true")]),
        (
            "partial-filter",
            &[("remote.origin.partialCloneFilter", "blob:none")],
        ),
        ("bare", &[("core.bare", "true")]),
        ("worktree-escape", &[("core.worktree", "/tmp")]),
    ];
    for (name, settings) in cases {
        let repo = init_fixture_repo(name);
        for (k, v) in *settings {
            run_git_setup(repo.path(), &["config", k, v]);
        }
        let trusted = TrustedProjectRoot::resolve_from_hub(
            "proj-u",
            [HubProjectRef {
                id: "proj-u",
                workspace_root: repo.path().to_str().unwrap(),
                archived: false,
            }],
        )
        .unwrap();
        assert!(
            matches!(
                build_safe_git_args(
                    &trusted,
                    &DesktopGitQuery::Status {
                        project_id: "proj-u".into()
                    }
                ),
                Err(LocalCliError::Rejected { .. })
            ),
            "expected `{name}` to fail closed"
        );
    }
    let promisor_repo = init_fixture_repo("promisor-pack");
    fs::create_dir_all(promisor_repo.path().join(".git/objects/pack")).unwrap();
    fs::write(
        promisor_repo
            .path()
            .join(".git/objects/pack/pack-test.promisor"),
        "",
    )
    .unwrap();
    let trusted_p = TrustedProjectRoot::resolve_from_hub(
        "proj-pp",
        [HubProjectRef {
            id: "proj-pp",
            workspace_root: promisor_repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    assert!(matches!(
        build_safe_git_args(
            &trusted_p,
            &DesktopGitQuery::Status {
                project_id: "proj-pp".into()
            }
        ),
        Err(LocalCliError::Rejected { .. })
    ));
    for (label, extra) in [
        ("include", "\n[include]\n\tpath = /tmp/other\n"),
        ("malformed", "\n[broken\n"),
    ] {
        let repo = init_fixture_repo(label);
        let cfg_path = repo.path().join(".git/config");
        fs::write(
            &cfg_path,
            format!("{}{extra}", fs::read_to_string(&cfg_path).unwrap()),
        )
        .unwrap();
        let trusted = TrustedProjectRoot::resolve_from_hub(
            "proj-inc",
            [HubProjectRef {
                id: "proj-inc",
                workspace_root: repo.path().to_str().unwrap(),
                archived: false,
            }],
        )
        .unwrap();
        assert!(
            matches!(
                build_safe_git_args(
                    &trusted,
                    &DesktopGitQuery::Status {
                        project_id: "proj-inc".into()
                    }
                ),
                Err(LocalCliError::Rejected { .. })
            ),
            "expected `{label}` config to fail closed"
        );
    }
}

#[cfg(unix)]
fn is_process_dead(pid: &str) -> bool {
    use std::process::Stdio;
    let status = Command::new("/bin/kill")
        .args(["-0", pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    if !status.success() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, after_comm)| after_comm.split_whitespace().next())
                .is_some_and(|state| matches!(state, "Z" | "X" | "x")),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(unix)]
#[test]
fn git_deadline_covers_process_tree_and_open_pipes() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    let repo = init_fixture_repo("git-deadline");
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "proj-dl",
        [HubProjectRef {
            id: "proj-dl",
            workspace_root: repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    let make_script = |name: &str, body: &str| {
        let path = repo.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    };
    let pid_file = repo.path().join("grandchild.pid");
    let tmp_pid_file = repo.path().join("grandchild.pid.tmp");
    let pipe_holder = make_script(
        "pipe-holder.sh",
        &format!(
            "sleep 5 & echo $! > '{}' && mv '{}' '{}' ; exit 0",
            tmp_pid_file.display(),
            tmp_pid_file.display(),
            pid_file.display()
        ),
    );
    let start = Instant::now();
    let res = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-dl".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(pipe_holder),
            timeout: Duration::from_millis(100),
            ..Default::default()
        },
    );
    let elapsed = start.elapsed();
    assert!(matches!(res, Err(LocalCliError::Unconfirmed { .. })));
    assert!(
        elapsed < Duration::from_millis(800),
        "deadline exceeded via open pipe: {elapsed:?}"
    );
    if let Ok(pid_str) = fs::read_to_string(&pid_file) {
        let pid = pid_str.trim();
        assert!(!pid.is_empty(), "grandchild pid file should not be empty");
        let kill_wait_deadline = Instant::now() + Duration::from_secs(2);
        let mut dead = is_process_dead(pid);
        while !dead && Instant::now() < kill_wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
            dead = is_process_dead(pid);
        }
        assert!(dead, "grandchild pid {pid} should be killed");
    }
    let slow = make_script("slow-dl.sh", "sleep 5");
    let t2 = Instant::now();
    let r2 = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "proj-dl".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(slow),
            timeout: Duration::from_millis(100),
            ..Default::default()
        },
    );
    assert!(matches!(r2, Err(LocalCliError::Unconfirmed { .. })));
    assert!(
        t2.elapsed() < Duration::from_millis(800),
        "slow process deadline exceeded: {:?}",
        t2.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn escaped_git_descendant_cannot_hold_reader_past_deadline() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    let repo = init_fixture_repo("git-escaped");
    let trusted = TrustedProjectRoot::resolve_from_hub(
        "escaped",
        [HubProjectRef {
            id: "escaped",
            workspace_root: repo.path().to_str().unwrap(),
            archived: false,
        }],
    )
    .unwrap();
    let script = repo.path().join("escape.sh");
    fs::write(&script, "#!/bin/sh\npython3 -c 'import os,time; pid=os.fork(); (os.setsid(),time.sleep(1)) if pid == 0 else None'\nexit 0\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let start = Instant::now();
    let result = run_local_git_query(
        &trusted,
        &DesktopGitQuery::Status {
            project_id: "escaped".into(),
        },
        &DesktopGitConfig {
            git_binary: Some(script),
            timeout: Duration::from_millis(120),
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(LocalCliError::Unconfirmed { .. })));
    assert!(start.elapsed() < Duration::from_millis(800));
}
