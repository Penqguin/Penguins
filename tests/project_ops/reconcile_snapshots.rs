use super::{project, shell};
use penguins::env::local::LocalEnvironment;
use penguins::env::local_cli::LocalCliError;
use penguins::env::local_cli::projects::{
    ProjectIdentity, ProjectOperation, ProjectReconciliation, ProjectRemoveRequest,
    ProjectRenameRequest, classify_mutation_error, execute_project_operation,
    reconcile_project_operation, reconcile_project_snapshot,
};
use penguins::env::{
    Environment, EnvironmentError, ReconcileShellSnapshot, ShellSnapshot, ThreadShellRecord,
};
use penguins::protocol::{
    EnvironmentKind, InteractionMode, RuntimeMode, ThreadLineage, ThreadMeta,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::net::TcpListener;
use std::thread;
use tungstenite::{Message, accept};

fn thread_record(thread_id: &str, project_id: &str) -> ThreadShellRecord {
    ThreadShellRecord {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: thread_id.into(),
            project_id: project_id.into(),
            title: "Thread".into(),
            status: "idle".into(),
            active_run_id: None,
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: None,
            branch: None,
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled: false,
            updated_at: None,
        },
        pending_request_ids: Vec::new(),
        queued_count: 0,
        last_run_failed: false,
    }
}

fn with_mock_shell_env<T>(
    snapshot_payload: Value,
    f: impl FnOnce(&mut LocalEnvironment) -> T,
) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = accept(tcp).unwrap();
        let req: Value = loop {
            if let Message::Text(text) = ws.read().unwrap() {
                break serde_json::from_str(&text).unwrap();
            }
        };
        let frame = json!({
            "_tag": "Chunk",
            "requestId": req["id"],
            "values": [{ "kind": "snapshot", "snapshot": snapshot_payload }]
        });
        ws.send(Message::Text(frame.to_string().into())).unwrap();
    });
    let mut env =
        LocalEnvironment::connect_to("local", "Local", format!("http://{addr}"), "tok").unwrap();
    let out = f(&mut env);
    let _ = server.join();
    out
}

fn fetch_reconcile_from_mock(
    snapshot_payload: Value,
) -> Result<ReconcileShellSnapshot, EnvironmentError> {
    with_mock_shell_env(snapshot_payload, |env| env.fetch_shell_for_reconcile())
}

#[test]
fn remove_requires_complete_validated_fresh_snapshot_and_checks_threads() {
    let target_rec = project("proj-1", "Alpha", "/repos/alpha", false);
    let other_rec = project("proj-2", "Beta", "/repos/beta", false);
    let target = ProjectIdentity::from_record("local", &target_rec);
    let remove_safe =
        ProjectOperation::Remove(ProjectRemoveRequest::new(target.clone()).with_confirmed(true));
    let remove_force = ProjectOperation::Remove(
        ProjectRemoveRequest::new(target)
            .with_force(true)
            .with_confirmed(true),
    );
    for bad_projects in [
        vec![project("", "Broken", "/repos/x", false)],
        vec![project("  ", "Broken", "/repos/x", false)],
        vec![project(" proj-2 ", "Broken", "/repos/x", false)],
        vec![project("proj-2", "Beta", "", false)],
        vec![project("proj-2", "Beta", "   ", false)],
        vec![other_rec.clone(), other_rec.clone()],
    ] {
        let snap = shell(bad_projects);
        for op in [&remove_safe, &remove_force] {
            assert!(matches!(
                reconcile_project_operation(op, "local", EnvironmentKind::Local, &snap),
                Err(LocalCliError::Unconfirmed { .. })
            ));
        }
    }
    let with_related = ShellSnapshot {
        projects: vec![other_rec.clone()],
        threads: vec![thread_record("t-1", "proj-1")],
        workflows: Vec::new(),
    };
    for op in [&remove_safe, &remove_force] {
        assert!(matches!(
            reconcile_project_operation(op, "local", EnvironmentKind::Local, &with_related),
            Err(LocalCliError::Unconfirmed { .. })
        ));
    }
    for bad_thread in [
        thread_record("", "proj-2"),
        thread_record("t-1", ""),
        thread_record("t-1", "   "),
        thread_record("t-1", " proj-1 "),
    ] {
        let snap = ShellSnapshot {
            projects: vec![other_rec.clone()],
            threads: vec![bad_thread],
            workflows: Vec::new(),
        };
        assert!(matches!(
            reconcile_project_operation(&remove_force, "local", EnvironmentKind::Local, &snap),
            Err(LocalCliError::Unconfirmed { .. })
        ));
    }
    let clean_after = ShellSnapshot {
        projects: vec![other_rec],
        threads: vec![thread_record("t-other", "proj-2")],
        workflows: Vec::new(),
    };
    assert_eq!(
        reconcile_project_operation(&remove_force, "local", EnvironmentKind::Local, &clean_after)
            .unwrap(),
        ProjectReconciliation::Removed {
            project_id: "proj-1".into(),
            previous_title: "Alpha".into(),
            workspace_root: "/repos/alpha".into(),
            forced: true,
        }
    );
}

#[test]
fn remove_reconcile_checks_archived_threads_and_malformed_snapshots() {
    let target =
        ProjectIdentity::from_record("local", &project("proj-1", "Alpha", "/repos/alpha", false));
    let remove_safe =
        ProjectOperation::Remove(ProjectRemoveRequest::new(target.clone()).with_confirmed(true));
    let remove_force = ProjectOperation::Remove(
        ProjectRemoveRequest::new(target)
            .with_force(true)
            .with_confirmed(true),
    );
    let bad_payloads = [
        json!({ "projects": [{ "id": "proj-1", "title": "Alpha" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [{ "title": "Missing ID", "workspaceRoot": "/repos/alpha" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [{ "id": "", "title": "Empty ID", "workspaceRoot": "/repos/alpha" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [{ "id": "proj-2", "title": 42, "workspaceRoot": "/repos/beta" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": ["not-an-object"], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [], "threads": [{ "id": "t-1" }], "archivedThreads": [] }),
        json!({ "projects": [], "threads": [{ "id": "t-1", "projectId": 123 }], "archivedThreads": [] }),
        json!({ "projects": [], "threads": [{ "projectId": "proj-1" }], "archivedThreads": [] }),
        json!({ "projects": [], "threads": ["not-an-object"], "archivedThreads": [] }),
        // Missing, null, non-array, or malformed archivedThreads cannot prove absence.
        json!({ "projects": [], "threads": [] }),
        json!({ "projects": [], "threads": [], "archivedThreads": null }),
        json!({ "projects": [], "threads": [], "archivedThreads": {} }),
        json!({ "projects": [], "threads": [], "archivedThreads": ["bad"] }),
        json!({ "projects": [], "threads": [], "archivedThreads": [{ "id": "a-1" }] }),
        json!({ "projects": [], "threads": [], "archivedThreads": [{ "id": "a-1", "projectId": 7 }] }),
        json!({ "projects": [], "threads": [], "archivedThreads": [{ "projectId": "proj-1" }] }),
        // Archived thread still belonging to the removed project must block confirmation.
        json!({ "projects": [], "threads": [], "archivedThreads": [{ "id": "a-1", "projectId": "proj-1" }] }),
    ];
    for payload in bad_payloads {
        let fresh = fetch_reconcile_from_mock(payload.clone()).unwrap();
        assert!(
            fresh.shell.threads.is_empty(),
            "archived must stay out of active threads: {payload}"
        );
        for op in [&remove_safe, &remove_force] {
            let res = reconcile_project_snapshot(op, "local", EnvironmentKind::Local, &fresh);
            assert!(
                matches!(res, Err(LocalCliError::Unconfirmed { .. })),
                "expected Unconfirmed for {payload}, got {res:?}"
            );
        }
    }
    // Unrelated archived thread + unrelated project missing title still confirm forced removal,
    // and archived entries stay out of active UI threads.
    let ok_payload = json!({
        "projects": [{ "id": "proj-2", "workspaceRoot": "/repos/beta" }],
        "threads": [],
        "archivedThreads": [{ "id": "a-other", "projectId": "proj-2" }]
    });
    let normal = with_mock_shell_env(ok_payload.clone(), |env| env.fetch_shell()).unwrap();
    assert!(normal.threads.is_empty());
    assert_eq!(normal.projects[0].title, "Project");
    let fresh = fetch_reconcile_from_mock(ok_payload).unwrap();
    assert!(fresh.shell.threads.is_empty());
    assert_eq!(
        reconcile_project_snapshot(&remove_force, "local", EnvironmentKind::Local, &fresh).unwrap(),
        ProjectReconciliation::Removed {
            project_id: "proj-1".into(),
            previous_title: "Alpha".into(),
            workspace_root: "/repos/alpha".into(),
            forced: true,
        }
    );
}

#[test]
fn rename_rejects_missing_or_null_title_and_keeps_strictness_targeted() {
    let target =
        ProjectIdentity::from_record("local", &project("proj-1", "Alpha", "/repos/alpha", false));
    let rename_to_project =
        ProjectOperation::Rename(ProjectRenameRequest::new(target, "Project").with_confirmed(true));
    // Missing, null, or non-string title MUST NOT default to "Project" and falsely confirm.
    for payload in [
        json!({ "projects": [{ "id": "proj-1", "workspaceRoot": "/repos/alpha" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [{ "id": "proj-1", "title": null, "workspaceRoot": "/repos/alpha" }], "threads": [], "archivedThreads": [] }),
        json!({ "projects": [{ "id": "proj-1", "title": 42, "workspaceRoot": "/repos/alpha" }], "threads": [], "archivedThreads": [] }),
    ] {
        let fresh = fetch_reconcile_from_mock(payload.clone()).unwrap();
        assert!(
            matches!(
                reconcile_project_snapshot(
                    &rename_to_project,
                    "local",
                    EnvironmentKind::Local,
                    &fresh
                ),
                Err(LocalCliError::Unconfirmed { .. })
            ),
            "must not falsely confirm rename for {payload}"
        );
    }
    // Explicit "Project" title DOES confirm even if unrelated project/thread/archived entries are quirky.
    let explicit_ok = json!({
        "projects": [
            { "id": "proj-1", "title": "Project", "workspaceRoot": "/repos/alpha" },
            { "id": "proj-2", "title": null, "workspaceRoot": "/repos/beta" }
        ],
        "threads": ["bad-thread"],
        "archivedThreads": null
    });
    let fresh = fetch_reconcile_from_mock(explicit_ok).unwrap();
    assert_eq!(
        reconcile_project_snapshot(&rename_to_project, "local", EnvironmentKind::Local, &fresh)
            .unwrap(),
        ProjectReconciliation::Renamed {
            project_id: "proj-1".into(),
            previous_title: "Alpha".into(),
            title: "Project".into(),
            workspace_root: "/repos/alpha".into(),
        }
    );
    // Normal loads remain lenient on quirky unrelated records and keep archived out of active UI.
    let normal = with_mock_shell_env(
        json!({
            "projects": [
                { "id": "proj-1", "workspaceRoot": "/repos/alpha" },
                { "id": "bad-proj" }
            ],
            "threads": [{ "id": "t-1", "projectId": "proj-1" }],
            "archivedThreads": [{ "id": "a-1", "projectId": "proj-1" }]
        }),
        |env| env.fetch_shell(),
    )
    .unwrap();
    assert_eq!(normal.projects.len(), 1);
    assert_eq!(normal.projects[0].title, "Project");
    assert_eq!(normal.threads.len(), 1);
    assert_eq!(normal.threads[0].meta.thread_id, "t-1");
}

#[test]
fn signal_termination_and_ambiguous_rejected_errors_become_unconfirmed() {
    let target_rec = project("proj-1", "Alpha", "/repos/alpha", false);
    let target = ProjectIdentity::from_record("local", &target_rec);
    let remove_op =
        ProjectOperation::Remove(ProjectRemoveRequest::new(target).with_confirmed(true));
    for ambiguous in [
        LocalCliError::Rejected {
            exit_code: None,
            reason: "Local CLI exited with status signal: 9 (SIGKILL).".into(),
        },
        LocalCliError::Rejected {
            exit_code: None,
            reason: "terminated".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(137),
            reason: "killed".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(143),
            reason: "exited".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(-1),
            reason: "abnormal exit".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "Local CLI exited with status signal: 15 (SIGTERM).".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "Request timed out waiting for server".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "Connection closed before response".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "broken pipe while writing".into(),
        },
        LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "operation interrupted".into(),
        },
    ] {
        assert!(matches!(
            classify_mutation_error(ambiguous.clone()),
            LocalCliError::Unconfirmed { .. }
        ));
        let fetches = RefCell::new(0usize);
        let dispatches = RefCell::new(0usize);
        let res = execute_project_operation(
            &remove_op,
            "local",
            EnvironmentKind::Local,
            || {
                *fetches.borrow_mut() += 1;
                Ok(shell(vec![target_rec.clone()]))
            },
            |_argv| {
                *dispatches.borrow_mut() += 1;
                Err(ambiguous.clone())
            },
        );
        assert!(matches!(res, Err(EnvironmentError::Unconfirmed(_))));
        assert_eq!(*fetches.borrow(), 1);
        assert_eq!(*dispatches.borrow(), 1);
    }
    assert!(matches!(
        classify_mutation_error(LocalCliError::Rejected {
            exit_code: Some(1),
            reason: "Project `proj-1` still has active threads.".into(),
        }),
        LocalCliError::Rejected { .. }
    ));
}
