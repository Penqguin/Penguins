use penguins::env::local_cli::LocalCliError;
use penguins::env::local_cli::workflows::{
    WorkflowCancelRequest, WorkflowListQuery, WorkflowOperation, WorkflowQuestionsQuery,
    WorkflowRawOutput, WorkflowResult, WorkflowResumeRequest, WorkflowRunStatus, WorkflowShowQuery,
    WorkflowSignalDelivery, WorkflowSignalRequest, WorkflowStartRequest, WorkflowStepStatus,
    WorkflowWithdrawRequest, decode_detail_output, decode_list_output, decode_questions_output,
    decode_signal_ack, deterministic_signal_id, format_action_lines, format_detail_lines,
    format_list_lines, format_question_lines, parse_next_before_cursor, run_workflow_operation,
    sanitize_workflow_text,
};
use serde_json::Value;
use std::collections::VecDeque;

const RUN_A: &str = "000000000000000000000000000000a1";
const RUN_B: &str = "000000000000000000000000000000b2";
const RUN_C: &str = "000000000000000000000000000000c3";
const RUN_D: &str = "000000000000000000000000000000d4";

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/hybrid/workflow/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed reading {path}: {e}"))
}

fn contract_case(name: &str) -> Value {
    let parsed: Value = serde_json::from_str(&fixture("cli_contracts.json")).unwrap();
    parsed["cases"][name].clone()
}

fn ok_out(stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> WorkflowRawOutput {
    WorkflowRawOutput {
        exit_code: Some(0),
        success: true,
        stdout: stdout.as_ref().to_vec(),
        stderr: stderr.as_ref().to_vec(),
    }
}

fn err_out(code: i32, stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> WorkflowRawOutput {
    WorkflowRawOutput {
        exit_code: Some(code),
        success: false,
        stdout: stdout.as_ref().to_vec(),
        stderr: stderr.as_ref().to_vec(),
    }
}

struct MockStep {
    expected_argv: Vec<String>,
    result: Result<WorkflowRawOutput, LocalCliError>,
}

struct MockRunner {
    steps: VecDeque<MockStep>,
    recorded: Vec<Vec<String>>,
}

impl MockRunner {
    fn new(steps: Vec<MockStep>) -> Self {
        Self {
            steps: steps.into(),
            recorded: Vec::new(),
        }
    }

    fn run(&mut self, argv: &[String]) -> Result<WorkflowRawOutput, LocalCliError> {
        self.recorded.push(argv.to_vec());
        let step = self
            .steps
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected extra CLI call: {argv:?}"));
        assert_eq!(argv, step.expected_argv.as_slice(), "argv mismatch");
        step.result
    }

    fn assert_drained(&self) {
        assert!(
            self.steps.is_empty(),
            "{} unconsumed mock steps",
            self.steps.len()
        );
    }
}

fn vec_str(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn decodes_all_list_show_and_question_fixtures() {
    assert!(
        decode_list_output(fixture("list_empty.json").as_bytes(), b"")
            .unwrap()
            .runs
            .is_empty()
    );
    let waiting = decode_list_output(fixture("list_waiting.json").as_bytes(), b"").unwrap();
    assert_eq!(waiting.runs.len(), 3);
    assert!(
        waiting
            .runs
            .iter()
            .all(|r| r.status == WorkflowRunStatus::Waiting)
    );

    let paused = decode_list_output(fixture("list_paused.json").as_bytes(), b"").unwrap();
    assert_eq!(paused.runs.len(), 1);
    assert_eq!(paused.runs[0].status, WorkflowRunStatus::Paused);
    assert_eq!(paused.runs[0].pauses, 1);

    let mixed = decode_list_output(fixture("list_mixed.json").as_bytes(), b"").unwrap();
    assert_eq!(mixed.runs.len(), 4);
    assert_eq!(mixed.runs[0].status, WorkflowRunStatus::Completed);
    assert_eq!(mixed.runs[1].status, WorkflowRunStatus::Cancelled);
    assert_eq!(mixed.runs[2].status, WorkflowRunStatus::Stopped);

    let limit2 = contract_case("list_limit2");
    let page1 = decode_list_output(
        limit2["stdout"].as_str().unwrap().as_bytes(),
        limit2["stderr"].as_str().unwrap().as_bytes(),
    )
    .unwrap();
    assert_eq!(page1.runs.len(), 2);
    assert_eq!(page1.next_before.as_deref(), Some(RUN_C));
    assert_eq!(
        parse_next_before_cursor("More runs follow: pass --before -bad for next page."),
        None
    );

    let page2 = decode_list_output(fixture("list_page2.json").as_bytes(), b"").unwrap();
    assert_eq!(page2.runs.len(), 2);
    assert!(page2.next_before.is_none());

    for (name, expected_status) in [
        ("show_waiting.json", WorkflowRunStatus::Waiting),
        ("show_paused.json", WorkflowRunStatus::Paused),
        ("show_completed.json", WorkflowRunStatus::Completed),
        ("show_stopped.json", WorkflowRunStatus::Stopped),
        ("show_cancelled.json", WorkflowRunStatus::Cancelled),
    ] {
        let detail = decode_detail_output(fixture(name).as_bytes()).unwrap();
        assert_eq!(detail.run.status, expected_status, "{name}");
    }
    let show_cancelled = decode_detail_output(fixture("show_cancelled.json").as_bytes()).unwrap();
    assert_eq!(show_cancelled.steps[1].status, WorkflowStepStatus::Failed);

    assert!(
        decode_questions_output(fixture("questions_empty.json").as_bytes())
            .unwrap()
            .is_empty()
    );
    let qs = decode_questions_output(fixture("questions_waiting.json").as_bytes()).unwrap();
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[0].run_id, RUN_A);
    assert_eq!(qs[0].request.choices, vec!["Approve", "Reject"]);

    let no_kind =
        decode_questions_output(fixture("questions_waiting_no_kind.json").as_bytes()).unwrap();
    assert_eq!(no_kind.len(), 1);
    assert!(no_kind[0].kind.is_none());
    assert!(no_kind[0].request.kind.is_none());
}

#[test]
fn validates_exact_argv_builders_and_serde_roundtrip() {
    let list_op = WorkflowOperation::List(WorkflowListQuery {
        status: Some(WorkflowRunStatus::Waiting),
        tag: Some("ops".into()),
        subject: Some("pr-1".into()),
        limit: Some(2),
        before: Some(RUN_C.into()),
    });
    assert_eq!(
        list_op.args().unwrap(),
        vec_str(&[
            "workflow",
            "list",
            "--status",
            "waiting",
            "--tag",
            "ops",
            "--subject",
            "pr-1",
            "--limit",
            "2",
            "--before",
            RUN_C,
            "--json"
        ])
    );

    let show_op = WorkflowOperation::Show(WorkflowShowQuery::new(RUN_A));
    assert_eq!(
        show_op.args().unwrap(),
        vec_str(&["workflow", "show", RUN_A, "--json"])
    );

    let qs_op = WorkflowOperation::Questions(WorkflowQuestionsQuery {
        kind: Some("approval".into()),
    });
    assert_eq!(
        qs_op.args().unwrap(),
        vec_str(&["workflow", "questions", "--kind", "approval", "--json"])
    );

    let start_op = WorkflowOperation::Start(WorkflowStartRequest {
        workflow: "inert-approval".into(),
        idempotency_key: Some("fixture-run-a".into()),
        input_json: Some("{\"name\":\"alpha\"}".into()),
    });
    assert_eq!(
        start_op.args().unwrap(),
        vec_str(&[
            "workflow",
            "start",
            "--key",
            "fixture-run-a",
            "--input",
            "{\"name\":\"alpha\"}",
            "--json",
            "inert-approval"
        ])
    );

    let resume_op = WorkflowOperation::Resume(WorkflowResumeRequest {
        run_id: RUN_D.into(),
    });
    assert_eq!(
        resume_op.args().unwrap(),
        vec_str(&["workflow", "resume", RUN_D, "--json"])
    );

    let cancel_op = WorkflowOperation::Cancel(WorkflowCancelRequest {
        run_id: RUN_C.into(),
        reason: Some("fixture cancel".into()),
    });
    assert_eq!(
        cancel_op.args().unwrap(),
        vec_str(&[
            "workflow",
            "cancel",
            RUN_C,
            "--reason",
            "fixture cancel",
            "--json"
        ])
    );

    let withdraw_op = WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
        run_id: RUN_B.into(),
        wait: "approve".into(),
        reason: Some("fixture timeout".into()),
        expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
    });
    assert_eq!(
        withdraw_op.args().unwrap(),
        vec_str(&[
            "workflow",
            "withdraw",
            "--run",
            RUN_B,
            "--wait",
            "approve",
            "--reason",
            "fixture timeout",
            "--json"
        ])
    );

    let qs = decode_questions_output(fixture("questions_waiting.json").as_bytes()).unwrap();
    let sig_req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();
    let sig_op = WorkflowOperation::Signal(sig_req.clone());
    let sig_argv = sig_op.args().unwrap();
    assert!(
        !sig_argv.iter().any(|a| a == "--json"),
        "signal must never pass --json"
    );
    assert_eq!(
        sig_argv,
        vec_str(&[
            "workflow",
            "signal",
            "--run",
            RUN_A,
            "--wait",
            "approve",
            "--id",
            &sig_req.signal_id,
            "{\"choice\":\"Approve\"}"
        ])
    );

    for op in [
        list_op,
        show_op,
        qs_op,
        start_op,
        resume_op,
        cancel_op,
        withdraw_op,
        sig_op,
    ] {
        let json = serde_json::to_string(&op).unwrap();
        let roundtrip: WorkflowOperation = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, op);
    }

    assert!(matches!(
        WorkflowOperation::Show(WorkflowShowQuery::new("-evil")).args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
    assert!(matches!(
        WorkflowOperation::Start(WorkflowStartRequest {
            workflow: "inert".into(),
            idempotency_key: None,
            input_json: Some("not-json".into()),
        })
        .args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
    assert!(matches!(
        WorkflowOperation::List(WorkflowListQuery {
            limit: Some(0),
            ..Default::default()
        })
        .args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn deterministic_signal_id_is_stable_and_sensitive_to_every_field() {
    let base = deterministic_signal_id(
        "local",
        RUN_A,
        "approve",
        "2026-01-01T00:00:02.000Z",
        "Approve",
    );
    assert_eq!(
        base,
        deterministic_signal_id(
            "local",
            RUN_A,
            "approve",
            "2026-01-01T00:00:02.000Z",
            "Approve"
        )
    );
    assert!(base.starts_with("pgw-"));
    assert_ne!(
        base,
        deterministic_signal_id(
            "remote",
            RUN_A,
            "approve",
            "2026-01-01T00:00:02.000Z",
            "Approve"
        )
    );
    assert_ne!(
        base,
        deterministic_signal_id(
            "local",
            RUN_B,
            "approve",
            "2026-01-01T00:00:02.000Z",
            "Approve"
        )
    );
    assert_ne!(
        base,
        deterministic_signal_id(
            "local",
            RUN_A,
            "approve2",
            "2026-01-01T00:00:02.000Z",
            "Approve"
        )
    );
    assert_ne!(
        base,
        deterministic_signal_id(
            "local",
            RUN_A,
            "approve",
            "2026-01-01T00:00:03.000Z",
            "Approve"
        )
    );
    assert_ne!(
        base,
        deterministic_signal_id(
            "local",
            RUN_A,
            "approve",
            "2026-01-01T00:00:02.000Z",
            "Reject"
        )
    );
    assert_ne!(
        deterministic_signal_id("ab", "c", "w", "t", "x"),
        deterministic_signal_id("a", "bc", "w", "t", "x")
    );
}

#[test]
fn unknown_or_malformed_question_schemas_fail_closed() {
    for bad in [
        r#"[{"runId":"r1","name":"q","kind":"freeform","askedAt":"2026-01-01T00:00:00Z","request":{"title":"Why?","choices":["Ok"],"kind":"freeform"}}]"#,
        r#"[{"runId":"r1","name":"q","askedAt":"2026-01-01T00:00:00Z","request":{"title":"Ok?","choices":["Yes"],"allowOther":true}}]"#,
        r#"[{"runId":"r1","name":"q","askedAt":"2026-01-01T00:00:00Z","request":{"title":"Ok?","choices":[]}}]"#,
        r#"[{"runId":"r1","name":"q","askedAt":"2026-01-01T00:00:00Z","request":{"title":"Ok?","choices":["Yes","Yes"]}}]"#,
    ] {
        assert!(
            matches!(
                decode_questions_output(bad.as_bytes()),
                Err(LocalCliError::Unsupported { .. })
            ),
            "expected Unsupported for {bad}"
        );
    }
    assert!(matches!(
        decode_questions_output(b"{}"),
        Err(LocalCliError::ParseError { .. })
    ));
    assert!(matches!(
        decode_signal_ack("pgw-1", b"Maybe delivered.", b""),
        Err(LocalCliError::ParseError { .. })
    ));
}

#[test]
fn signal_rechecks_fresh_show_and_questions_and_reconciles() {
    let qs_raw = fixture("questions_waiting.json");
    let qs = decode_questions_output(qs_raw.as_bytes()).unwrap();
    let req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();
    let sig_case = contract_case("signal_approve");

    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(&qs_raw, "")),
        },
        MockStep {
            expected_argv: req.args().unwrap(),
            result: Ok(ok_out(sig_case["stdout"].as_str().unwrap(), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_completed.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);

    let WorkflowResult::Action(outcome) =
        run_workflow_operation(&WorkflowOperation::Signal(req.clone()), |argv| {
            runner.run(argv)
        })
        .unwrap()
    else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(!outcome.noop);
    assert!(outcome.reconciled);
    assert!(outcome.settled);
    assert_eq!(
        outcome.signal_ack.as_ref().unwrap().delivery,
        WorkflowSignalDelivery::Delivered
    );
    assert_eq!(
        outcome.reconciled_show.as_ref().unwrap().run.status,
        WorkflowRunStatus::Completed
    );

    // Duplicate delivery is decoded cleanly as AlreadyDelivered no-op.
    let dup = contract_case("signal_duplicate");
    let ack = decode_signal_ack(
        &req.signal_id,
        dup["stdout"].as_str().unwrap().as_bytes(),
        b"",
    )
    .unwrap();
    assert_eq!(ack.delivery, WorkflowSignalDelivery::AlreadyDelivered);

    // Stale askedAt fails closed without invoking signal.
    let mut stale_req = req.clone();
    stale_req.asked_at = "2026-01-01T00:00:99.000Z".into();
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(&qs_raw, "")),
        },
    ]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(stale_req), |argv| {
        runner.run(argv)
    })
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Rejected { .. }));
    assert_eq!(runner.recorded.len(), 2);

    // Missing question / non-waiting run fails closed without invoking signal.
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
        result: Ok(ok_out(fixture("show_completed.json"), "")),
    }]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(req.clone()), |argv| {
        runner.run(argv)
    })
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Rejected { .. }));
    assert_eq!(runner.recorded.len(), 1);

    // Invalid choice against fresh questions fails closed without invoking signal.
    let mut bad_choice = req.clone();
    bad_choice.choice = "Override".into();
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(&qs_raw, "")),
        },
    ]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(bad_choice), |argv| {
        runner.run(argv)
    })
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Rejected { .. }));
    assert_eq!(runner.recorded.len(), 2);

    // Unknown schema during fresh recheck fails closed as Unsupported without invoking signal.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(
                r#"[{"runId":"000000000000000000000000000000a1","name":"approve","askedAt":"2026-01-01T00:00:02.000Z","request":{"title":"New?","choices":["Yes"],"inputSchema":{}}}]"#,
                "",
            )),
        },
    ]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(req), |argv| runner.run(argv))
        .unwrap_err();
    assert!(matches!(err, LocalCliError::Unsupported { .. }));
    assert_eq!(runner.recorded.len(), 2);
}

#[test]
fn start_resume_cancel_withdraw_reconcile_and_never_auto_retry() {
    // Withdraw returns immediate waiting snapshot then settles to stopped on follow-up show/questions.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("action_withdraw_immediate.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&[
                "workflow",
                "withdraw",
                "--run",
                RUN_B,
                "--wait",
                "approve",
                "--reason",
                "fixture timeout",
                "--json",
            ]),
            result: Ok(ok_out(fixture("action_withdraw_immediate.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("show_stopped.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);
    let WorkflowResult::Action(withdraw_out) = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: Some("fixture timeout".into()),
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert_eq!(
        withdraw_out.immediate.as_ref().unwrap().run.status,
        WorkflowRunStatus::Waiting
    );
    assert_eq!(
        withdraw_out.reconciled_show.as_ref().unwrap().run.status,
        WorkflowRunStatus::Stopped
    );
    assert!(withdraw_out.settled);

    // Repeat cancel exit-0 stderr notice is captured as no-op.
    let cancel_again = contract_case("err_cancel_again");
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "cancel", RUN_C, "--reason", "repeat", "--json"]),
            result: Ok(ok_out(
                cancel_again["stdout"].as_str().unwrap(),
                cancel_again["stderr"].as_str().unwrap(),
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_C, "--json"]),
            result: Ok(ok_out(fixture("show_cancelled.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);
    let WorkflowResult::Action(cancel_out) = run_workflow_operation(
        &WorkflowOperation::Cancel(WorkflowCancelRequest {
            run_id: RUN_C.into(),
            reason: Some("repeat".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    assert!(cancel_out.noop);
    assert!(
        cancel_out
            .stderr_notice
            .as_deref()
            .unwrap()
            .contains("nothing to cancel")
    );

    // Resume timeout returns Unconfirmed with exactly one call (zero auto retry).
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "resume", RUN_D, "--json"]),
        result: Err(LocalCliError::Unconfirmed {
            reason: "timed out".into(),
        }),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Unconfirmed { .. }));
    assert_eq!(runner.recorded.len(), 1);

    // Unrecognized --json flag error from cli_contracts classifies as Unsupported.
    let json_flag_err = contract_case("err_signal_json_flag");
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&[
            "workflow",
            "show",
            "00000000000000000000000000000000",
            "--json",
        ]),
        result: Ok(err_out(
            1,
            json_flag_err["stdout"].as_str().unwrap(),
            json_flag_err["stderr"].as_str().unwrap(),
        )),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Show(WorkflowShowQuery::new("00000000000000000000000000000000")),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Unsupported { .. }));

    // Start reconciles via follow-up show.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&[
                "workflow",
                "start",
                "--key",
                "fixture-run-a",
                "--json",
                "inert-approval",
            ]),
            result: Ok(ok_out(fixture("action_start.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
    ]);
    let WorkflowResult::Action(start_out) = run_workflow_operation(
        &WorkflowOperation::Start(WorkflowStartRequest {
            workflow: "inert-approval".into(),
            idempotency_key: Some("fixture-run-a".into()),
            input_json: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(start_out.settled);
    assert_eq!(
        start_out.reconciled_show.as_ref().unwrap().run.status,
        WorkflowRunStatus::Waiting
    );
}

#[test]
fn display_lines_sanitize_ansi_and_control_characters() {
    assert_eq!(
        sanitize_workflow_text("ok \u{1b}[31mred\u{1b}[0m\nline\t2\u{0}"),
        "ok red line 2"
    );
    let mut page = decode_list_output(fixture("list_page1.json").as_bytes(), b"").unwrap();
    page.runs[0].title = Some("Bad \u{1b}[31mTitle\u{1b}[0m\nnext".into());
    page.next_before = Some(RUN_C.into());
    let lines = format_list_lines(&page);
    assert!(
        lines
            .iter()
            .all(|l| !l.contains('\u{1b}') && !l.contains('\n'))
    );
    assert!(lines.last().unwrap().contains("--before"));

    let mut detail = decode_detail_output(fixture("show_stopped.json").as_bytes()).unwrap();
    detail.steps[1].detail = Some("withdrawn \u{1b}]0;pwn\u{7}done".into());
    let detail_lines = format_detail_lines(&detail);
    assert!(
        detail_lines
            .iter()
            .all(|l| !l.contains('\u{1b}') && !l.contains('\u{7}'))
    );

    let mut qs = decode_questions_output(fixture("questions_waiting.json").as_bytes()).unwrap();
    qs[0].request.title = "Approve\u{1b}[33m?\u{1b}[0m".into();
    let q_lines = format_question_lines(&qs);
    assert!(q_lines[0].contains("Approve?"));
    assert!(q_lines[0].contains("Approve | Reject"));

    let action_lines = format_action_lines(&match run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| {
            if argv[1] == "resume" {
                Ok(ok_out(
                    fixture("action_resume.json"),
                    "notice \u{1b}[32mhi\u{1b}[0m",
                ))
            } else {
                Err(LocalCliError::Unconfirmed {
                    reason: "follow-up timeout".into(),
                })
            }
        },
    )
    .unwrap()
    {
        WorkflowResult::Action(a) => *a,
        _ => unreachable!(),
    });
    assert!(action_lines.iter().all(|l| !l.contains('\u{1b}')));
    assert!(
        action_lines
            .iter()
            .any(|l| l.contains("reconciliation warning"))
    );
    assert!(
        action_lines
            .iter()
            .any(|l| l.contains("immediate: running"))
    );
}

#[test]
fn contract_error_cases_and_withdraw_recheck_fail_closed() {
    // err_show_missing -> Rejected (not Unsupported).
    let show_missing = contract_case("err_show_missing");
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: show_missing["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect(),
        result: Ok(err_out(
            1,
            show_missing["stdout"].as_str().unwrap(),
            show_missing["stderr"].as_str().unwrap(),
        )),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Show(WorkflowShowQuery::new("00000000000000000000000000000000")),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        LocalCliError::Rejected {
            exit_code: Some(1),
            ..
        }
    ));

    // err_resume_not_paused -> exit 0 no-op.
    let resume_noop = contract_case("err_resume_not_paused");
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "resume", RUN_A, "--json"]),
            result: Ok(ok_out(
                resume_noop["stdout"].as_str().unwrap(),
                resume_noop["stderr"].as_str().unwrap(),
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_completed.json"), "")),
        },
    ]);
    let WorkflowResult::Action(res_out) = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_A.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    assert!(res_out.noop && res_out.settled);

    // err_withdraw_closed -> exit 0 no-op.
    let wd_noop = contract_case("err_withdraw_closed");
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("action_withdraw_immediate.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&[
                "workflow", "withdraw", "--run", RUN_B, "--wait", "approve", "--reason", "repeat",
                "--json",
            ]),
            result: Ok(ok_out(
                wd_noop["stdout"].as_str().unwrap(),
                wd_noop["stderr"].as_str().unwrap(),
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("show_stopped.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);
    let WorkflowResult::Action(wd_out) = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: Some("repeat".into()),
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    assert!(wd_out.noop && wd_out.settled);

    // Withdraw with stale expected_asked_at fails closed before dispatching withdraw.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_waiting.json"), "")),
        },
    ]);
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_A.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:59.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    assert!(matches!(err, LocalCliError::Rejected { .. }));
    assert_eq!(runner.recorded.len(), 2);

    // Signal delivery with failed follow-up reconciliation still returns delivered (no retry).
    let qs_raw = fixture("questions_waiting.json");
    let qs = decode_questions_output(qs_raw.as_bytes()).unwrap();
    let req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(&qs_raw, "")),
        },
        MockStep {
            expected_argv: req.args().unwrap(),
            result: Ok(ok_out("Delivered.", "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Err(LocalCliError::Unconfirmed {
                reason: "show timed out".into(),
            }),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);
    let WorkflowResult::Action(sig_out) =
        run_workflow_operation(&WorkflowOperation::Signal(req), |argv| runner.run(argv)).unwrap()
    else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(!sig_out.reconciled);
    assert!(!sig_out.settled);
    assert!(sig_out.reconciliation_error.is_some());
    assert_eq!(
        sig_out.signal_ack.unwrap().delivery,
        WorkflowSignalDelivery::Delivered
    );

    // Metadata invariants.
    let list_op = WorkflowOperation::List(WorkflowListQuery::default());
    assert!(!list_op.is_mutating() && list_op.expects_json());
    let qs_req = &qs[0];
    let sig_op = WorkflowOperation::Signal(
        WorkflowSignalRequest::for_question("local", qs_req, "Reject").unwrap(),
    );
    assert!(sig_op.is_mutating() && !sig_op.expects_json());
}
