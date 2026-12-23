use penguins::env::local_cli::projects::{
    PROJECT_OP_ALLOW_AUTO_RETRY, PROJECT_OP_INCLUDE_BASE_DIR, PROJECT_OP_USES_JSON_OUTPUT,
    ProjectCliCommand, ProjectIdentity, ProjectOperation, ProjectReconciliation,
    ProjectRemoveRequest, ProjectRenameRequest, classify_mutation_error, ensure_local_allowed,
    execute_project_operation, parse_project_command, reconcile_project_operation,
    reconcile_with_fetch_shell, resolve_project_selector, should_fallback_to_local_cli,
    validate_project_id, validate_project_title,
};
use penguins::env::local_cli::{LocalCliError, LocalCliOpKind};
use penguins::env::{EnvironmentError, ProjectRecord, ShellSnapshot};
use penguins::protocol::EnvironmentKind;
use std::cell::RefCell;
use std::collections::VecDeque;

#[path = "project_ops/reconcile_snapshots.rs"]
mod reconcile_snapshots;

fn project(id: &str, title: &str, root: &str, archived: bool) -> ProjectRecord {
    ProjectRecord {
        id: id.into(),
        title: title.into(),
        workspace_root: root.into(),
        archived,
    }
}

fn shell(projects: Vec<ProjectRecord>) -> ShellSnapshot {
    ShellSnapshot {
        projects,
        threads: Vec::new(),
        workflows: Vec::new(),
    }
}

#[test]
fn serde_round_trip_and_safe_defaults_for_force_and_confirmation() {
    let target =
        ProjectIdentity::from_record("local", &project("proj-1", "Alpha", "/repos/alpha", false));
    let rename = ProjectOperation::Rename(ProjectRenameRequest::new(target.clone(), "Beta"));
    assert!(!rename.is_confirmed());
    assert!(!rename.allow_auto_retry());
    const {
        assert!(!PROJECT_OP_ALLOW_AUTO_RETRY);
        assert!(!PROJECT_OP_USES_JSON_OUTPUT);
        assert!(PROJECT_OP_INCLUDE_BASE_DIR);
    }
    assert_eq!(
        rename.kind(),
        LocalCliOpKind::Mutating {
            idempotency_key: None,
            reconcile_target: "project:proj-1".into(),
        }
    );

    assert_eq!(rename.label(), "t3 project rename proj-1");
    assert_eq!(
        rename.confirmation_summary().action,
        "Rename project `Alpha` to `Beta`"
    );

    let rename_json = serde_json::to_string(&rename).unwrap();
    let decoded_rename: ProjectOperation = serde_json::from_str(&rename_json).unwrap();
    assert_eq!(decoded_rename, rename);

    // Omitting `force` and `confirmed` in serialized remove payloads defaults both to `false`.
    let raw_remove = r#"{
        "op": "remove",
        "args": {
            "target": {
                "env_id": "local",
                "project_id": "proj-1",
                "title": "Alpha",
                "workspace_root": "/repos/alpha"
            }
        }
    }"#;
    let decoded_remove: ProjectOperation = serde_json::from_str(raw_remove).unwrap();
    let ProjectOperation::Remove(req) = decoded_remove else {
        panic!("expected remove operation");
    };
    assert!(!req.force);
    assert!(!req.confirmed);
    assert!(!req.target.archived);
    assert!(matches!(
        req.validate(),
        Err(LocalCliError::InvalidInput { .. })
    ));

    let ctor_remove = ProjectRemoveRequest::new(target);
    assert!(!ctor_remove.force);
    assert!(!ctor_remove.confirmed);
}

#[test]
fn validates_project_id_title_and_explicit_confirmation() {
    for good_id in [
        "proj-1",
        "550e8400-e29b-41d4-a716-446655440000",
        "proj:abc_2.0",
    ] {
        assert!(validate_project_id(good_id).is_ok(), "id `{good_id}`");
    }
    for bad_id in [
        "",
        " ",
        "proj 1",
        " proj-1",
        "proj-1 ",
        "-evil",
        "--force",
        ".",
        "..",
        "/repos/alpha",
        "a\\b",
        "proj\n1",
        "proj\x1b[31m",
    ] {
        assert!(
            matches!(
                validate_project_id(bad_id),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected id `{bad_id:?}` rejected"
        );
    }
    assert!(matches!(
        validate_project_id(&"a".repeat(257)),
        Err(LocalCliError::InvalidInput { .. })
    ));

    for good_title in ["Alpha", "My Cool Project", "Penguins v2 (local)"] {
        assert!(
            validate_project_title(good_title).is_ok(),
            "title `{good_title}`"
        );
    }
    for bad_title in [
        "",
        "   ",
        " Alpha",
        "Alpha ",
        "-flag",
        "Bad\nTitle",
        "Bad\0",
    ] {
        assert!(
            matches!(
                validate_project_title(bad_title),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected title `{bad_title:?}` rejected"
        );
    }
    assert!(matches!(
        validate_project_title(&"x".repeat(201)),
        Err(LocalCliError::InvalidInput { .. })
    ));

    let target =
        ProjectIdentity::from_record("local", &project("proj-1", "Alpha", "/repos/alpha", false));
    // Unconfirmed rename/remove never pass validation or build argv.
    let unconfirmed_rename =
        ProjectOperation::Rename(ProjectRenameRequest::new(target.clone(), "Beta"));
    assert!(matches!(
        unconfirmed_rename.args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
    let unconfirmed_remove = ProjectOperation::Remove(ProjectRemoveRequest::new(target.clone()));
    assert!(matches!(
        unconfirmed_remove.args(),
        Err(LocalCliError::InvalidInput { .. })
    ));

    // No-op rename is rejected even when confirmed.
    let noop_rename =
        ProjectOperation::Rename(ProjectRenameRequest::new(target, "Alpha").with_confirmed(true));
    assert!(matches!(
        noop_rename.validate(),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn builds_exact_local_only_argv_and_blocks_remote_targets() {
    let target =
        ProjectIdentity::from_record("local", &project("proj-42", "Alpha", "/repos/alpha", false));
    let rename = ProjectOperation::Rename(
        ProjectRenameRequest::new(target.clone(), "Beta Project").with_confirmed(true),
    );
    assert_eq!(
        rename.args_for("local", EnvironmentKind::Local).unwrap(),
        vec!["project", "rename", "proj-42", "Beta Project"]
    );
    assert!(!rename.args().unwrap().contains(&"--json".to_owned()));
    assert!(!rename.args().unwrap().contains(&"--base-dir".to_owned()));

    let remove_safe =
        ProjectOperation::Remove(ProjectRemoveRequest::new(target.clone()).with_confirmed(true));
    assert_eq!(
        remove_safe
            .args_for("local", EnvironmentKind::Local)
            .unwrap(),
        vec!["project", "remove", "proj-42"]
    );
    assert!(!remove_safe.args().unwrap().contains(&"--force".to_owned()));

    let remove_force = ProjectOperation::Remove(
        ProjectRemoveRequest::new(target)
            .with_force(true)
            .with_confirmed(true),
    );
    assert_eq!(
        remove_force
            .args_for("local", EnvironmentKind::Local)
            .unwrap(),
        vec!["project", "remove", "--force", "proj-42"]
    );
    assert_eq!(remove_safe.label(), "t3 project remove proj-42");
    assert!(!remove_safe.confirmation_summary().force);
    assert!(
        remove_safe
            .confirmation_summary()
            .warning
            .contains("without --force")
    );
    assert_eq!(remove_force.label(), "t3 project remove --force proj-42");
    let summary = remove_force.confirmation_summary();
    assert!(summary.force);
    assert!(summary.warning.contains("--force"));
    assert!(summary.warning.contains("ALL of its threads"));

    // ANSI/control characters are stripped in confirmation summaries.
    let dirty_target = ProjectIdentity::from_record(
        "local",
        &project("proj-ansi", "App\x1b[31m", "/repos/app\x1b[0m", false),
    );
    let dirty_summary =
        ProjectOperation::Remove(ProjectRemoveRequest::new(dirty_target)).confirmation_summary();
    assert_eq!(dirty_summary.title, "App");
    assert_eq!(dirty_summary.workspace_root, "/repos/app");

    // Remote and secondary local env IDs fail closed with Unsupported.
    for (env_id, kind) in [
        ("vps", EnvironmentKind::Remote),
        ("local", EnvironmentKind::Remote),
        ("secondary-local", EnvironmentKind::Local),
    ] {
        assert!(matches!(
            ensure_local_allowed(env_id, kind),
            Err(LocalCliError::Unsupported { .. })
        ));
        assert!(matches!(
            remove_safe.args_for(env_id, kind),
            Err(LocalCliError::Unsupported { .. })
        ));
    }

    let remote_target =
        ProjectIdentity::from_record("vps", &project("proj-1", "Alpha", "/repos/alpha", false));
    let remote_op =
        ProjectOperation::Remove(ProjectRemoveRequest::new(remote_target).with_confirmed(true));
    assert!(matches!(
        remote_op.args_for("local", EnvironmentKind::Local),
        Err(LocalCliError::Unsupported { .. })
    ));
}

#[test]
fn resolves_selectors_by_stable_id_and_rejects_ambiguous_titles() {
    let projects = vec![
        project("proj-1", "Shared", "/repos/one", false),
        project("proj-2", "Shared", "/repos/two", false),
        project("proj-2-title", "proj-1", "/repos/three", false),
    ];

    // Exact stable ID takes precedence over another project's matching title.
    let resolved = resolve_project_selector("local", "proj-1", &projects).unwrap();
    assert_eq!(resolved.project_id, "proj-1");
    assert_eq!(resolved.workspace_root, "/repos/one");

    // Duplicate title is rejected instead of guessing.
    let err = resolve_project_selector("local", "Shared", &projects).unwrap_err();
    assert!(matches!(err, LocalCliError::InvalidInput { .. }));
    assert!(err.to_string().contains("ambiguous"));

    // Missing selector is rejected.
    let err = resolve_project_selector("local", "nope", &projects).unwrap_err();
    assert!(matches!(err, LocalCliError::Rejected { .. }));

    // Unique title resolves to stable ID.
    let unique = vec![project("proj-9", "Unique Name", "/repos/unique", true)];
    let resolved = resolve_project_selector("local", "Unique Name", &unique).unwrap();
    assert_eq!(resolved.project_id, "proj-9");
    assert!(resolved.archived);
}

#[test]
fn parses_projects_slash_command_safely() {
    assert_eq!(parse_project_command("").unwrap(), ProjectCliCommand::List);
    assert_eq!(
        parse_project_command("  list  ").unwrap(),
        ProjectCliCommand::List
    );
    assert_eq!(
        parse_project_command(r#"rename "My App" "My New App""#).unwrap(),
        ProjectCliCommand::Rename {
            selector: "My App".into(),
            new_title: "My New App".into(),
        }
    );
    assert_eq!(
        parse_project_command("rename proj-1 New Title").unwrap(),
        ProjectCliCommand::Rename {
            selector: "proj-1".into(),
            new_title: "New Title".into(),
        }
    );
    assert_eq!(
        parse_project_command("remove proj-1").unwrap(),
        ProjectCliCommand::Remove {
            selector: "proj-1".into(),
            force: false,
        }
    );
    assert_eq!(
        parse_project_command("remove proj-1 --force").unwrap(),
        ProjectCliCommand::Remove {
            selector: "proj-1".into(),
            force: true,
        }
    );
    assert_eq!(
        parse_project_command("remove --force 'My App'").unwrap(),
        ProjectCliCommand::Remove {
            selector: "My App".into(),
            force: true,
        }
    );

    for bad in [
        "list extra",
        "rename proj-1",
        "rename proj-1 --force",
        "rename proj-1 -evil",
        "remove",
        "remove --force",
        "remove proj-1 --force --force",
        "remove proj-1 --json",
        "remove proj-1 extra",
        "rename 'unclosed title",
        "delete proj-1",
    ] {
        assert!(
            matches!(
                parse_project_command(bad),
                Err(LocalCliError::InvalidInput { .. })
            ),
            "expected `{bad}` rejected"
        );
    }
}

#[test]
fn validates_identity_drift_against_fresh_snapshot_before_dispatch() {
    let before = project("proj-1", "Alpha", "/repos/alpha", false);
    let target = ProjectIdentity::from_record("local", &before);
    let op =
        ProjectOperation::Rename(ProjectRenameRequest::new(target, "Beta").with_confirmed(true));

    let drifted_cases = [
        shell(vec![]),
        shell(vec![project("proj-1", "Other", "/repos/alpha", false)]),
        shell(vec![project("proj-1", "Alpha", "/repos/moved", false)]),
        shell(vec![project("proj-1", "Alpha", "/repos/alpha", true)]),
        shell(vec![
            project("proj-1", "Alpha", "/repos/alpha", false),
            project("proj-1", "Alpha", "/repos/alpha", false),
        ]),
    ];

    for drifted in drifted_cases {
        let dispatched = RefCell::new(false);
        let res = execute_project_operation(
            &op,
            "local",
            EnvironmentKind::Local,
            || Ok(drifted.clone()),
            |_argv| {
                *dispatched.borrow_mut() = true;
                Ok(())
            },
        );
        assert!(matches!(res, Err(EnvironmentError::Rejected(_))));
        assert!(
            !*dispatched.borrow(),
            "stale/drifted snapshot must never dispatch CLI mutation"
        );
    }
}

#[test]
fn reconciles_from_fresh_fetch_shell_and_never_retries_on_failure_or_drift() {
    let before = project("proj-1", "Alpha", "/repos/alpha", false);
    let after_rename = project("proj-1", "Beta", "/repos/alpha", false);
    let target = ProjectIdentity::from_record("local", &before);
    let rename_op = ProjectOperation::Rename(
        ProjectRenameRequest::new(target.clone(), "Beta").with_confirmed(true),
    );

    // Happy rename: preflight matches, dispatched once, post-mutation fetch_shell confirms new title.
    let snapshots = RefCell::new(VecDeque::from([
        Ok(shell(vec![before.clone()])),
        Ok(shell(vec![after_rename.clone()])),
    ]));
    let seen_argv = RefCell::new(Vec::<Vec<String>>::new());
    let reconciled = execute_project_operation(
        &rename_op,
        "local",
        EnvironmentKind::Local,
        || snapshots.borrow_mut().pop_front().unwrap(),
        |argv| {
            seen_argv.borrow_mut().push(argv.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        reconciled,
        ProjectReconciliation::Renamed {
            project_id: "proj-1".into(),
            previous_title: "Alpha".into(),
            title: "Beta".into(),
            workspace_root: "/repos/alpha".into(),
        }
    );
    assert_eq!(
        *seen_argv.borrow(),
        vec![vec!["project", "rename", "proj-1", "Beta"]]
    );

    // CLI accepted (exit 0), but fresh snapshot still has old title => Unconfirmed (no retry).
    let stale_after = RefCell::new(VecDeque::from([
        Ok(shell(vec![before.clone()])),
        Ok(shell(vec![before.clone()])),
    ]));
    let calls = RefCell::new(0usize);
    let err = execute_project_operation(
        &rename_op,
        "local",
        EnvironmentKind::Local,
        || stale_after.borrow_mut().pop_front().unwrap(),
        |_argv| {
            *calls.borrow_mut() += 1;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(matches!(err, EnvironmentError::Unconfirmed(_)));
    assert_eq!(*calls.borrow(), 1);

    // Rename accepted, but project disappeared or gained unexpected title => Unconfirmed.
    assert!(matches!(
        reconcile_project_operation(&rename_op, "local", EnvironmentKind::Local, &shell(vec![])),
        Err(LocalCliError::Unconfirmed { .. })
    ));
    assert!(matches!(
        reconcile_project_operation(
            &rename_op,
            "local",
            EnvironmentKind::Local,
            &shell(vec![project("proj-1", "Gamma", "/repos/alpha", false)]),
        ),
        Err(LocalCliError::Unconfirmed { .. })
    ));

    // Preflight fetch_shell error never dispatches CLI.
    let preflight_dispatched = RefCell::new(false);
    let preflight_err = execute_project_operation(
        &rename_op,
        "local",
        EnvironmentKind::Local,
        || Err(EnvironmentError::Unavailable("server down".into())),
        |_argv| {
            *preflight_dispatched.borrow_mut() = true;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(matches!(preflight_err, EnvironmentError::Unavailable(_)));
    assert!(!*preflight_dispatched.borrow());

    // Dispatch returning Unconfirmed returns immediately with zero retry and zero extra fetch.
    let unconfirmed_fetches = RefCell::new(0usize);
    let unconfirmed_dispatches = RefCell::new(0usize);
    let dispatch_err = execute_project_operation(
        &rename_op,
        "local",
        EnvironmentKind::Local,
        || {
            *unconfirmed_fetches.borrow_mut() += 1;
            Ok(shell(vec![before.clone()]))
        },
        |_argv| {
            *unconfirmed_dispatches.borrow_mut() += 1;
            Err(LocalCliError::Unconfirmed {
                reason: "timed out".into(),
            })
        },
    )
    .unwrap_err();
    assert!(matches!(dispatch_err, EnvironmentError::Unconfirmed(_)));
    assert_eq!(*unconfirmed_fetches.borrow(), 1);
    assert_eq!(*unconfirmed_dispatches.borrow(), 1);

    // Happy remove: fresh snapshot confirms project_id is absent.
    let remove_op =
        ProjectOperation::Remove(ProjectRemoveRequest::new(target).with_confirmed(true));
    let remove_snapshots = RefCell::new(VecDeque::from([
        Ok(shell(vec![before.clone()])),
        Ok(shell(vec![])),
    ]));
    let reconciled_remove = execute_project_operation(
        &remove_op,
        "local",
        EnvironmentKind::Local,
        || remove_snapshots.borrow_mut().pop_front().unwrap(),
        |_argv| Ok(()),
    )
    .unwrap();
    assert_eq!(
        reconciled_remove,
        ProjectReconciliation::Removed {
            project_id: "proj-1".into(),
            previous_title: "Alpha".into(),
            workspace_root: "/repos/alpha".into(),
            forced: false,
        }
    );

    // Remove accepted, but project still present => Unconfirmed.
    let still_there = reconcile_project_operation(
        &remove_op,
        "local",
        EnvironmentKind::Local,
        &shell(vec![before.clone()]),
    );
    assert!(matches!(
        still_there,
        Err(LocalCliError::Unconfirmed { .. })
    ));

    // fetch_shell failure after acceptance => Unconfirmed, never success.
    let fetch_failed =
        reconcile_with_fetch_shell(&remove_op, "local", EnvironmentKind::Local, || {
            Err(EnvironmentError::Transport("socket closed".into()))
        });
    assert!(matches!(
        fetch_failed,
        Err(EnvironmentError::Unconfirmed(_))
    ));

    // Ambiguous post-dispatch errors map to Unconfirmed and never retry.
    assert!(matches!(
        classify_mutation_error(LocalCliError::OutputTooLarge { limit_bytes: 128 }),
        LocalCliError::Unconfirmed { .. }
    ));
    assert!(matches!(
        classify_mutation_error(LocalCliError::ParseError {
            reason: "bad".into()
        }),
        LocalCliError::Unconfirmed { .. }
    ));
    assert!(matches!(
        classify_mutation_error(LocalCliError::Io {
            reason: "broken pipe".into()
        }),
        LocalCliError::Unconfirmed { .. }
    ));
    // Non-spawn / definitive errors remain intact.
    assert!(matches!(
        classify_mutation_error(LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "has threads".into()
        }),
        LocalCliError::Rejected { .. }
    ));
    assert!(matches!(
        classify_mutation_error(LocalCliError::Busy {
            reason: "queue full".into()
        }),
        LocalCliError::Busy { .. }
    ));

    // Remote never dispatches CLI or runs fetch_shell.
    let remote_fetch = RefCell::new(false);
    let remote_dispatch = RefCell::new(false);
    let remote_res = execute_project_operation(
        &remove_op,
        "vps",
        EnvironmentKind::Remote,
        || {
            *remote_fetch.borrow_mut() = true;
            Ok(shell(vec![before.clone()]))
        },
        |_argv| {
            *remote_dispatch.borrow_mut() = true;
            Ok(())
        },
    );
    assert!(matches!(remote_res, Err(EnvironmentError::Unsupported(_))));
    assert!(!*remote_fetch.borrow());
    assert!(!*remote_dispatch.borrow());
}

#[test]
fn rpc_to_local_cli_fallback_is_strictly_limited_to_local_unsupported() {
    assert!(should_fallback_to_local_cli(
        &EnvironmentError::Unsupported("method not found".into()),
        "local",
        EnvironmentKind::Local,
    ));
    for err in [
        EnvironmentError::Rejected("project has active threads".into()),
        EnvironmentError::Unconfirmed("timed out".into()),
        EnvironmentError::Auth("denied".into()),
        EnvironmentError::Unavailable("down".into()),
        EnvironmentError::Transport("reset".into()),
    ] {
        assert!(
            !should_fallback_to_local_cli(&err, "local", EnvironmentKind::Local),
            "must not fall back on {err:?}"
        );
    }
    assert!(!should_fallback_to_local_cli(
        &EnvironmentError::Unsupported("method not found".into()),
        "vps",
        EnvironmentKind::Remote,
    ));
    assert!(!should_fallback_to_local_cli(
        &EnvironmentError::Unsupported("method not found".into()),
        "local",
        EnvironmentKind::Remote,
    ));
    assert!(!should_fallback_to_local_cli(
        &EnvironmentError::Unsupported("method not found".into()),
        "secondary-local",
        EnvironmentKind::Local,
    ));
}
