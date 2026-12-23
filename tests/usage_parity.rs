use penguins::env::capabilities::EnvironmentCapabilities;
use penguins::env::local_cli::{
    LocalCliError, UsageKind, UsageQuery, UsageReport, decode_usage_output,
};
use penguins::theme::Theme;
use penguins::tui::modals::UsageModal;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

#[test]
fn validates_usage_dates_and_cli_arguments_before_spawn() {
    let q = UsageQuery::parse_cli_args("").unwrap();
    assert_eq!(q.kind, UsageKind::Limits);
    assert_eq!(q.args(), vec!["usage", "limits"]);
    assert!(!q.args().contains(&"--json".to_owned()));

    let q = UsageQuery::parse_cli_args("tokens --since 2026-12-01 --until 2026-12-22").unwrap();
    assert_eq!(q.kind, UsageKind::Tokens);
    assert_eq!(
        q.args(),
        vec![
            "usage",
            "tokens",
            "--since",
            "2026-12-01",
            "--until",
            "2026-12-22"
        ]
    );

    let q = UsageQuery::parse_cli_args("cost --since=2024-02-29").unwrap();
    assert_eq!(q.kind, UsageKind::Cost);
    assert_eq!(q.args(), vec!["usage", "cost", "--since", "2024-02-29"]);

    for bad in [
        "limits --since 2026-12-01",
        "tokens --since 2025-02-29",
        "tokens --since 2026-13-01",
        "tokens --since 2026-12-25 --until 2026-12-01",
        "tokens --since -evil",
        "tokens --json",
        "unknown",
        "cost --until",
    ] {
        assert!(
            UsageQuery::parse_cli_args(bad).is_err(),
            "expected `{bad}` to be rejected"
        );
    }

    let bad_query = UsageQuery::tokens(Some("2026-02-30".into()), None);
    assert!(matches!(
        bad_query.validate(),
        Err(LocalCliError::InvalidInput { .. })
    ));
}

#[test]
fn decodes_verified_live_usage_limits_tokens_and_cost_schemas() {
    let limits_json = br#"{
        "readAt":"2026-12-22T22:32:18.841Z",
        "cached":true,
        "accounts":[{
            "id":"acc:codex",
            "driver":"codex",
            "displayName":"Codex",
            "email":"dev@example.com",
            "plan":"Plus",
            "limits":{
                "checkedAt":"2026-12-22T22:32:14.838Z",
                "windows":[
                    {"id":"primary","kind":"session","label":"Session","usedPercent":49,"remainingPercent":51,"resetsAt":"2026-12-23T00:33:13.000Z","windowDurationMins":300}
                ],
                "resetCredits":{"availableCount":1,"nextExpiresAt":"2026-12-26T06:08:52.000Z"}
            }
        }],
        "quotaSources":[],
        "notices":["Cached snapshot"],
        "futureField": 123
    }"#;
    let UsageReport::Limits(limits) = decode_usage_output(UsageKind::Limits, limits_json).unwrap()
    else {
        panic!("expected limits report");
    };
    assert!(limits.cached);
    assert_eq!(limits.accounts.len(), 1);
    assert_eq!(limits.accounts[0].display_name, "Codex");
    assert_eq!(limits.accounts[0].limits.windows[0].used_percent, 49.0);
    assert_eq!(
        limits.accounts[0]
            .limits
            .reset_credits
            .as_ref()
            .unwrap()
            .available_count,
        1
    );

    let tokens_json = br#"{
        "contractVersion":6,
        "readAt":"2026-12-22T22:32:55.370Z",
        "timeZone":"UTC",
        "sinceDay":"2026-12-22",
        "untilDay":"2026-12-22",
        "totalTokens":45303750,
        "totals":{"uncachedInputTokens":3122302,"cachedInputTokens":41611617,"cacheCreationTokens":0,"outputTokens":569831,"reasoningTokens":300042},
        "buckets":[{
            "day":"2026-12-22",
            "provider":"codex",
            "model":"gpt-6.2-sol",
            "totals":{"uncachedInputTokens":326845,"cachedInputTokens":2562757,"cacheCreationTokens":0,"outputTokens":10072,"reasoningTokens":896},
            "costUsd":1.01,
            "costSource":"modelPriced",
            "records":71,
            "sessions":9
        }],
        "sources":[],
        "unknownExtra":true
    }"#;
    let UsageReport::Tokens(tokens) = decode_usage_output(UsageKind::Tokens, tokens_json).unwrap()
    else {
        panic!("expected tokens report");
    };
    assert_eq!(tokens.total_tokens, 45_303_750);
    assert_eq!(tokens.buckets.len(), 1);
    assert_eq!(tokens.buckets[0].model, "gpt-6.2-sol");

    let cost_json = br#"{
        "contractVersion":6,
        "readAt":"2026-12-22T22:32:55.613Z",
        "timeZone":"UTC",
        "sinceDay":"2026-12-22",
        "untilDay":"2026-12-22",
        "costKind":"api-equivalent",
        "costUsd":18.73,
        "cacheSavingsUsd":127.22,
        "cacheSavingsStatus":"partial",
        "unpricedRecords":4,
        "buckets":[]
    }"#;
    let UsageReport::Cost(cost) = decode_usage_output(UsageKind::Cost, cost_json).unwrap() else {
        panic!("expected cost report");
    };
    assert_eq!(cost.cost_kind.as_deref(), Some("api-equivalent"));
    assert!((cost.cost_usd - 18.73).abs() < 0.001);
    assert!(cost.buckets.is_empty());

    assert!(matches!(
        decode_usage_output(UsageKind::Limits, b"not json"),
        Err(LocalCliError::ParseError { .. })
    ));
    assert!(matches!(
        decode_usage_output(UsageKind::Cost, br#"{"readAt":"now","buckets":[]}"#),
        Err(LocalCliError::ParseError { .. })
    ));
}

#[test]
fn usage_modal_renders_read_only_scrollable_narrow_and_no_color() {
    let mut caps = EnvironmentCapabilities::local_unknown("local");
    caps.cli_version = Some("0.1.18-nightly".into());
    caps.server_version = Some("0.1.16".into());
    caps.version_mismatch = true;

    let mut modal = UsageModal::new("local".into(), UsageKind::Limits, None, None, caps);
    let mut json = r#"{"readAt":"2026-12-22T22:32:18Z","cached":true,"accounts":["#.to_owned();
    for i in 0..20 {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            r#"{{"id":"a{i}","driver":"codex","displayName":"Account {i}\u001b[31m","plan":"Plus","limits":{{"checkedAt":"2026-12-22T22:32:14Z","windows":[{{"id":"w1","kind":"session","label":"Session","usedPercent":{pct},"remainingPercent":{rem}}}]}}}}"#,
            pct = i * 4,
            rem = 100 - i * 4
        ));
    }
    json.push_str(r#"],"notices":[]}"#);
    let report = decode_usage_output(UsageKind::Limits, json.as_bytes()).unwrap();
    modal.set_report(UsageKind::Limits, report);

    let backend = TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            modal.render(Rect::new(0, 0, 40, 12), f, Theme { color: false });
        })
        .unwrap();
    let buffer_text = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(buffer_text.contains("[Limits]"));
    assert!(buffer_text.contains("mismatch") || buffer_text.contains("!="));
    assert!(!buffer_text.contains('\u{1b}'));

    let before_scroll = modal.scroll_offset();
    let _ = modal.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert!(modal.scroll_offset() > before_scroll);
    let _ = modal.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(modal.scroll_offset(), 0);

    // Tab switch emits a request for Tokens without closing modal.
    let outcome = modal.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(modal.active_tab(), UsageKind::Tokens);
    assert!(matches!(
        outcome,
        penguins::tui::modals::ModalOutcome::Submit(
            penguins::tui::modals::ModalResult::UsageRequest {
                kind: UsageKind::Tokens,
                ..
            }
        )
    ));
}

#[test]
fn thread_pane_usage_works_without_project_preserves_draft_and_blocks_remote() {
    use penguins::config::Config;
    use penguins::env::local_cli::{LocalCliJobStatus, LocalCliJobUpdate, LocalCliResult};
    use penguins::protocol::{HubClient, HubEvent, HubRequest, HubResponse};
    use penguins::state::WorkspaceState;
    use penguins::tui::modals::Modal;
    use penguins::tui::thread_pane::ThreadPane;
    use std::time::Duration;

    struct MockClient {
        requests: Vec<HubRequest>,
        next_job_id: u64,
    }
    impl HubClient for MockClient {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            self.requests.push(req.clone());
            match req {
                HubRequest::GetCapabilities { env_id, .. } => {
                    Ok(HubResponse::Capabilities(if env_id == "local" {
                        EnvironmentCapabilities::local_unknown("local")
                    } else {
                        EnvironmentCapabilities::unsupported_remote("vps", "remote read-only")
                    }))
                }
                HubRequest::SubmitLocalCliJob { .. } => {
                    let id = self.next_job_id;
                    self.next_job_id += 1;
                    Ok(HubResponse::LocalCliJobSubmitted { job_id: id })
                }
                _ => Ok(HubResponse::Ok),
            }
        }
        fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let mut local_pane = ThreadPane::new_with_state(
        "p1".into(),
        "local".into(),
        None,
        None,
        &Config::default(),
        WorkspaceState::default(),
    );
    let mut client = MockClient {
        requests: Vec::new(),
        next_job_id: 1,
    };

    local_pane
        .apply_hub_event(HubEvent::Notice("ready".into()), &mut client)
        .unwrap();
    // Submit /usage directly through the pane key/command path.
    local_pane.handle_paste("/usage");
    local_pane
        .handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut client,
        )
        .unwrap();
    assert!(matches!(local_pane.modal, Some(Modal::Usage(_))));
    let submitted_usage = client
        .requests
        .iter()
        .any(|r| matches!(r, HubRequest::SubmitLocalCliJob { env_id, .. } if env_id == "local"));
    assert!(submitted_usage);

    // Deliver stale job update (job_id 999) — must be ignored.
    let stale_report = decode_usage_output(
        UsageKind::Limits,
        br#"{"readAt":"stale","cached":true,"accounts":[{"id":"s","driver":"codex","displayName":"StaleAccount","limits":{"windows":[]}}],"notices":[]}"#,
    )
    .unwrap();
    local_pane
        .apply_hub_event(
            HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
                env_id: "local".into(),
                job_id: 999,
                status: LocalCliJobStatus::Completed {
                    result: LocalCliResult::Usage(stale_report),
                },
            }),
            &mut client,
        )
        .unwrap();
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| local_pane.render(f, Rect::new(0, 0, 80, 24)))
        .unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !screen.contains("StaleAccount"),
        "stale job must be ignored"
    );

    // Deliver matching job update (job_id 2, since job_id 1 was ProbeCapabilities).
    let fresh_report = decode_usage_output(
        UsageKind::Limits,
        br#"{"readAt":"2026-12-22T22:32:18Z","cached":true,"accounts":[{"id":"f","driver":"codex","displayName":"FreshAccount","limits":{"windows":[]}}],"notices":[]}"#,
    )
    .unwrap();
    local_pane
        .apply_hub_event(
            HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
                env_id: "local".into(),
                job_id: 2,
                status: LocalCliJobStatus::Completed {
                    result: LocalCliResult::Usage(fresh_report),
                },
            }),
            &mut client,
        )
        .unwrap();
    terminal
        .draw(|f| local_pane.render(f, Rect::new(0, 0, 80, 24)))
        .unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(screen.contains("FreshAccount"), "matching job must render");

    // Close modal with Esc.
    local_pane
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(local_pane.modal.is_none());

    // Open /usage via Command Palette while composer holds a draft — draft must survive Esc.
    local_pane.handle_paste("keep this draft");
    local_pane
        .handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &mut client,
        )
        .unwrap();
    local_pane
        .handle_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut client,
        )
        .unwrap();
    for ch in "usage".chars() {
        local_pane
            .handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut client,
            )
            .unwrap();
    }
    local_pane
        .handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut client,
        )
        .unwrap();
    assert!(matches!(local_pane.modal, Some(Modal::Usage(_))));
    local_pane
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(local_pane.composer.text(), "keep this draft");
    // Re-open /usage on remote env — must NOT submit any local CLI job.
    let mut remote_pane = ThreadPane::new_with_state(
        "p2".into(),
        "vps".into(),
        None,
        None,
        &Config::default(),
        WorkspaceState::default(),
    );
    let mut remote_client = MockClient {
        requests: Vec::new(),
        next_job_id: 1,
    };
    remote_pane.handle_paste("/usage");
    remote_pane
        .handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut remote_client,
        )
        .unwrap();
    assert!(matches!(remote_pane.modal, Some(Modal::Usage(_))));
    assert!(
        !remote_client
            .requests
            .iter()
            .any(|r| matches!(r, HubRequest::SubmitLocalCliJob { .. })),
        "remote ThreadPane must never submit a local CLI job for /usage"
    );
}

#[test]
#[ignore = "live read-only check against installed t3 CLI"]
fn live_read_only_usage_limits_tokens_and_cost_decode_cleanly() {
    use penguins::env::local_cli::{
        LocalCliAdapter, LocalCliConfig, LocalCliJobStatus, LocalCliOperation, LocalCliResult,
    };
    use penguins::protocol::EnvironmentKind;
    use std::time::{Duration, Instant};

    let adapter = LocalCliAdapter::new(LocalCliConfig::default());
    let ops = vec![
        LocalCliOperation::ProbeCapabilities,
        LocalCliOperation::Usage(UsageQuery::limits()),
        LocalCliOperation::Usage(UsageQuery::tokens(None, None)),
        LocalCliOperation::Usage(UsageQuery::cost(None, None)),
    ];
    for op in ops {
        let label = op.label();
        let job_id = adapter.submit("local", EnvironmentKind::Local, op).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match adapter
                .poll("local", EnvironmentKind::Local, job_id)
                .unwrap()
            {
                LocalCliJobStatus::Completed { result } => {
                    match result {
                        LocalCliResult::Capabilities(caps) => {
                            assert!(caps.cli_version.is_some());
                        }
                        LocalCliResult::Usage(report) => {
                            assert!(matches!(
                                report,
                                UsageReport::Limits(_)
                                    | UsageReport::Tokens(_)
                                    | UsageReport::Cost(_)
                            ));
                        }
                        other => panic!("unexpected result for {label}: {other:?}"),
                    }
                    break;
                }
                LocalCliJobStatus::Failed { error } => {
                    panic!("live read-only op `{label}` failed: {error}");
                }
                LocalCliJobStatus::Pending | LocalCliJobStatus::Running => {
                    assert!(Instant::now() < deadline, "timed out waiting for `{label}`");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
}
