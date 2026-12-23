use penguins::env::local_cli::LocalCliError;
use penguins::env::local_cli::workflows::{
    WorkflowCancelRequest, WorkflowOperation, WorkflowQuestion, WorkflowRawOutput, WorkflowResult,
    WorkflowResumeRequest, WorkflowRunStatus, WorkflowShowQuery, WorkflowSignalDelivery,
    WorkflowSignalRequest, WorkflowStartRequest, WorkflowWithdrawRequest, decode_questions_output,
    decode_signal_ack, run_workflow_operation,
};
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

fn ok_out(stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> WorkflowRawOutput {
    WorkflowRawOutput {
        exit_code: Some(0),
        success: true,
        stdout: stdout.as_ref().to_vec(),
        stderr: stderr.as_ref().to_vec(),
    }
}

fn vec_str(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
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

#[test]
fn fetch_show_rejects_mismatched_run_id_across_read_recheck_and_reconcile() {
    // Direct Show returning RUN_B for RUN_A fails closed.
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
        result: Ok(ok_out(fixture("show_stopped.json"), "")),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Show(WorkflowShowQuery::new(RUN_A)),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    assert!(
        matches!(err, LocalCliError::ParseError { .. }),
        "expected ParseError on show runId mismatch, got {err:?}"
    );

    // Signal pre-dispatch recheck fails closed when show returns wrong runId.
    let qs_raw = fixture("questions_waiting.json");
    let qs = decode_questions_output(qs_raw.as_bytes()).unwrap();
    let sig_req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
        result: Ok(ok_out(fixture("show_stopped.json"), "")),
    }]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(sig_req), |argv| runner.run(argv))
        .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::ParseError { .. }));
    assert_eq!(runner.recorded.len(), 1);

    // Withdraw pre-dispatch recheck fails closed when show returns wrong runId.
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
        result: Ok(ok_out(fixture("show_stopped.json"), "")),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_A.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:02.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::ParseError { .. }));
    assert_eq!(runner.recorded.len(), 1);

    // Post-dispatch Start reconciliation rejects wrong runId in follow-up show.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "start", "--json", "inert-approval"]),
            result: Ok(ok_out(fixture("action_start.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_stopped.json"), "")),
        },
    ]);
    let WorkflowResult::Action(start_out) = run_workflow_operation(
        &WorkflowOperation::Start(WorkflowStartRequest {
            workflow: "inert-approval".into(),
            idempotency_key: None,
            input_json: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(start_out.reconciled_show.is_none());
    assert!(!start_out.reconciled);
    assert!(!start_out.settled);
    assert!(
        start_out
            .reconciliation_error
            .as_deref()
            .unwrap()
            .contains("show:")
    );
}

#[test]
fn immediate_mutation_run_id_mismatch_returns_unconfirmed_and_reconciles() {
    // Resume targeting RUN_D receives RUN_A detail payload -> Unconfirmed + fresh show on RUN_D.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "resume", RUN_D, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_D, "--json"]),
            result: Ok(ok_out(fixture("show_paused.json"), "")),
        },
    ]);
    let err = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains(RUN_D), "{reason}");
            assert!(reason.contains("status=paused"), "{reason}");
        }
        other => panic!("expected Unconfirmed for resume mismatch, got {other:?}"),
    }
    assert_eq!(runner.recorded.len(), 2);

    // Cancel targeting RUN_C receives RUN_A detail payload even with a no-op stderr line.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "cancel", RUN_C, "--json"]),
            result: Ok(ok_out(
                fixture("show_waiting.json"),
                "Run is cancelled; nothing to cancel.",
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
    let err = run_workflow_operation(
        &WorkflowOperation::Cancel(WorkflowCancelRequest {
            run_id: RUN_C.into(),
            reason: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains(RUN_C), "{reason}");
            assert!(reason.contains("status=cancelled"), "{reason}");
            assert!(reason.contains("open_questions=0"), "{reason}");
        }
        other => panic!("expected Unconfirmed for cancel mismatch, got {other:?}"),
    }
    assert_eq!(runner.recorded.len(), 3);

    // Withdraw targeting RUN_B receives RUN_A detail payload.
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
                "workflow", "withdraw", "--run", RUN_B, "--wait", "approve", "--json",
            ]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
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
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains(RUN_B), "{reason}");
            assert!(reason.contains("status=stopped"), "{reason}");
            assert!(reason.contains("open_questions=0"), "{reason}");
        }
        other => panic!("expected Unconfirmed for withdraw mismatch, got {other:?}"),
    }
    assert_eq!(runner.recorded.len(), 5);
}

#[test]
fn unknown_top_level_and_request_question_fields_fail_closed() {
    let bad_top_level = r#"[{"runId":"000000000000000000000000000000a1","name":"approve","askedAt":"2026-01-01T00:00:02.000Z","schemaVersion":2,"request":{"title":"Ok?","choices":["Approve","Reject"]}}]"#;
    let err = decode_questions_output(bad_top_level.as_bytes()).unwrap_err();
    assert!(
        matches!(err, LocalCliError::Unsupported { .. }),
        "expected Unsupported for unknown top-level field, got {err:?}"
    );

    // Direct serde deserialization of WorkflowQuestion also rejects unknown top-level fields.
    let single_bad = r#"{"runId":"000000000000000000000000000000a1","name":"approve","askedAt":"2026-01-01T00:00:02.000Z","extra":true,"request":{"title":"Ok?","choices":["Approve","Reject"]}}"#;
    assert!(serde_json::from_str::<WorkflowQuestion>(single_bad).is_err());

    // Unknown request field remains Unsupported.
    let bad_request = r#"[{"runId":"000000000000000000000000000000a1","name":"approve","askedAt":"2026-01-01T00:00:02.000Z","request":{"title":"Ok?","choices":["Approve","Reject"],"allowOther":true}}]"#;
    let err = decode_questions_output(bad_request.as_bytes()).unwrap_err();
    assert!(matches!(err, LocalCliError::Unsupported { .. }));

    // Unknown top-level field during Signal pre-dispatch recheck fails closed without dispatching.
    let qs = decode_questions_output(fixture("questions_waiting.json").as_bytes()).unwrap();
    let req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_A, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(bad_top_level, "")),
        },
    ]);
    let err = run_workflow_operation(&WorkflowOperation::Signal(req), |argv| runner.run(argv))
        .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::Unsupported { .. }));
    assert_eq!(runner.recorded.len(), 2);
}

#[test]
fn noop_does_not_imply_settled_on_failed_reconciliation_or_stale_fresh_state() {
    // Cancel no-op + failed show reconciliation => not settled.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "cancel", RUN_C, "--json"]),
            result: Ok(ok_out(
                fixture("action_cancel.json"),
                "Run is cancelled; nothing to cancel.",
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_C, "--json"]),
            result: Err(LocalCliError::Unconfirmed {
                reason: "show timed out".into(),
            }),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_empty.json"), "")),
        },
    ]);
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Cancel(WorkflowCancelRequest {
            run_id: RUN_C.into(),
            reason: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(!out.reconciled);
    assert!(!out.settled);
    assert!(out.reconciliation_error.is_some());

    // Resume no-op + mismatched follow-up show runId => not settled.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "resume", RUN_D, "--json"]),
            result: Ok(ok_out(
                fixture("action_resume.json"),
                "Run is running; nothing to resume.",
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_D, "--json"]),
            result: Ok(ok_out(fixture("show_waiting.json"), "")),
        },
    ]);
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(!out.reconciled);
    assert!(!out.settled);
    assert!(out.reconciliation_error.is_some());

    // Withdraw no-op + failed questions reconciliation => not settled.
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
                "workflow", "withdraw", "--run", RUN_B, "--wait", "approve", "--json",
            ]),
            result: Ok(ok_out(
                fixture("show_stopped.json"),
                "Run has no open question \"approve\"; nothing to withdraw.",
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("show_stopped.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Err(LocalCliError::Unconfirmed {
                reason: "questions timed out".into(),
            }),
        },
    ]);
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(!out.reconciled);
    assert!(!out.settled);
    assert!(out.reconciliation_error.is_some());

    // Withdraw no-op + fresh questions still open => not settled (relies on fresh state).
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
                "workflow", "withdraw", "--run", RUN_B, "--wait", "approve", "--json",
            ]),
            result: Ok(ok_out(
                fixture("show_stopped.json"),
                "Run has no open question \"approve\"; nothing to withdraw.",
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("show_stopped.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(fixture("questions_waiting.json"), "")),
        },
    ]);
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(out.reconciled);
    assert!(!out.settled);

    // Resume no-op + fresh show still paused => not settled.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "resume", RUN_D, "--json"]),
            result: Ok(ok_out(
                fixture("action_resume.json"),
                "Run is running; nothing to resume.",
            )),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_D, "--json"]),
            result: Ok(ok_out(fixture("show_paused.json"), "")),
        },
    ]);
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(out.reconciled);
    assert!(!out.settled);
    assert_eq!(
        out.reconciled_show.as_ref().unwrap().run.status,
        WorkflowRunStatus::Paused
    );
}

#[test]
fn scans_all_stderr_lines_for_noop_and_preserves_notices() {
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "cancel", RUN_C, "--json"]),
            result: Ok(ok_out(
                fixture("action_cancel.json"),
                "warning: deprecated option\n\nRun 000000000000000000000000000000c3 is cancelled; nothing to cancel.",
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
    let WorkflowResult::Action(out) = run_workflow_operation(
        &WorkflowOperation::Cancel(WorkflowCancelRequest {
            run_id: RUN_C.into(),
            reason: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap() else {
        panic!("expected action outcome");
    };
    runner.assert_drained();
    assert!(out.noop);
    assert!(out.settled);
    let notice = out.stderr_notice.as_deref().unwrap();
    assert!(notice.contains("warning: deprecated option"), "{notice}");
    assert!(notice.contains("nothing to cancel"), "{notice}");

    // Multi-line stderr on signal ack preserves all lines.
    let ack = decode_signal_ack(
        "pgw-1",
        b"Delivered.",
        b"info: line one\nwarning: line two\n",
    )
    .unwrap();
    assert_eq!(ack.delivery, WorkflowSignalDelivery::Delivered);
    let sig_notice = ack.notice.as_deref().unwrap();
    assert!(sig_notice.contains("info: line one"), "{sig_notice}");
    assert!(sig_notice.contains("warning: line two"), "{sig_notice}");
}

#[test]
fn withdraw_requires_expected_asked_at_and_never_bypasses_fresh_recheck() {
    let missing = WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
        run_id: RUN_B.into(),
        wait: "approve".into(),
        reason: None,
        expected_asked_at: None,
    });
    assert!(matches!(
        missing.validate(),
        Err(LocalCliError::InvalidInput { .. })
    ));
    assert!(matches!(
        missing.args(),
        Err(LocalCliError::InvalidInput { .. })
    ));
    let mut runner = MockRunner::new(vec![]);
    assert!(matches!(
        run_workflow_operation(&missing, |argv| runner.run(argv)),
        Err(LocalCliError::InvalidInput { .. })
    ));
    assert!(runner.recorded.is_empty());

    let bad_ts = WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
        run_id: RUN_B.into(),
        wait: "approve".into(),
        reason: None,
        expected_asked_at: Some("  ".into()),
    });
    assert!(matches!(
        bad_ts.validate(),
        Err(LocalCliError::InvalidInput { .. })
    ));

    // Unknown question schema during Withdraw recheck fails closed without dispatching withdraw.
    let bad_schema = r#"[{"runId":"000000000000000000000000000000b2","name":"approve","askedAt":"2026-01-01T00:00:05.000Z","schemaVersion":2,"request":{"title":"Ok?","choices":["Approve","Reject"]}}]"#;
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
            result: Ok(ok_out(fixture("action_withdraw_immediate.json"), "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "questions", "--json"]),
            result: Ok(ok_out(bad_schema, "")),
        },
    ]);
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::Unsupported { .. }));
    assert_eq!(runner.recorded.len(), 2);

    // Non-waiting run during Withdraw recheck fails closed without dispatching withdraw.
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "show", RUN_B, "--json"]),
        result: Ok(ok_out(fixture("show_stopped.json"), "")),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::Rejected { .. }));
    assert_eq!(runner.recorded.len(), 1);
}

#[test]
fn malformed_signal_ack_after_exit_zero_is_unconfirmed_and_reconciles() {
    let qs_raw = fixture("questions_waiting.json");
    let qs = decode_questions_output(qs_raw.as_bytes()).unwrap();
    let req = WorkflowSignalRequest::for_question("local", &qs[0], "Approve").unwrap();

    // Malformed signal stdout with successful reconcile -> Unconfirmed with fresh status.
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
            result: Ok(ok_out("Maybe delivered.", "")),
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
    let err = run_workflow_operation(&WorkflowOperation::Signal(req.clone()), |argv| {
        runner.run(argv)
    })
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains("status=completed"), "{reason}");
            assert!(reason.contains("open_questions=0"), "{reason}");
        }
        other => panic!("expected Unconfirmed for malformed signal ack, got {other:?}"),
    }

    // Malformed signal stdout with failed reconcile still returns Unconfirmed (no retry).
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
            result: Ok(ok_out("", "")),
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
    let err = run_workflow_operation(&WorkflowOperation::Signal(req), |argv| runner.run(argv))
        .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains("reconcile_error="), "{reason}");
            assert!(reason.contains("show timed out"), "{reason}");
        }
        other => panic!("expected Unconfirmed for malformed signal ack, got {other:?}"),
    }
}

#[test]
fn malformed_mutation_output_after_exit_zero_is_unconfirmed_and_reconciles_when_run_known() {
    // Start has no known runId before decode -> Unconfirmed without extra reconcile call.
    let mut runner = MockRunner::new(vec![MockStep {
        expected_argv: vec_str(&["workflow", "start", "--json", "inert-approval"]),
        result: Ok(ok_out("not-json", "")),
    }]);
    let err = run_workflow_operation(
        &WorkflowOperation::Start(WorkflowStartRequest {
            workflow: "inert-approval".into(),
            idempotency_key: None,
            input_json: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    assert!(matches!(err, LocalCliError::Unconfirmed { .. }), "{err:?}");
    assert_eq!(runner.recorded.len(), 1);

    // Resume malformed JSON -> Unconfirmed + fresh show on RUN_D.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "resume", RUN_D, "--json"]),
            result: Ok(ok_out("{broken", "")),
        },
        MockStep {
            expected_argv: vec_str(&["workflow", "show", RUN_D, "--json"]),
            result: Ok(ok_out(fixture("action_resume.json"), "")),
        },
    ]);
    let err = run_workflow_operation(
        &WorkflowOperation::Resume(WorkflowResumeRequest {
            run_id: RUN_D.into(),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains("status=running"), "{reason}");
        }
        other => panic!("expected Unconfirmed for malformed resume output, got {other:?}"),
    }

    // Cancel malformed JSON -> Unconfirmed + fresh show and questions on RUN_C.
    let mut runner = MockRunner::new(vec![
        MockStep {
            expected_argv: vec_str(&["workflow", "cancel", RUN_C, "--json"]),
            result: Ok(ok_out("{}", "")),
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
    let err = run_workflow_operation(
        &WorkflowOperation::Cancel(WorkflowCancelRequest {
            run_id: RUN_C.into(),
            reason: None,
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains("status=cancelled"), "{reason}");
            assert!(reason.contains("open_questions=0"), "{reason}");
        }
        other => panic!("expected Unconfirmed for malformed cancel output, got {other:?}"),
    }

    // Withdraw malformed JSON -> Unconfirmed + fresh show and questions on RUN_B.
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
                "workflow", "withdraw", "--run", RUN_B, "--wait", "approve", "--json",
            ]),
            result: Ok(ok_out("not-json", "")),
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
    let err = run_workflow_operation(
        &WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
            run_id: RUN_B.into(),
            wait: "approve".into(),
            reason: None,
            expected_asked_at: Some("2026-01-01T00:00:05.000Z".into()),
        }),
        |argv| runner.run(argv),
    )
    .unwrap_err();
    runner.assert_drained();
    match err {
        LocalCliError::Unconfirmed { reason } => {
            assert!(reason.contains("status=stopped"), "{reason}");
            assert!(reason.contains("open_questions=0"), "{reason}");
        }
        other => panic!("expected Unconfirmed for malformed withdraw output, got {other:?}"),
    }
}
