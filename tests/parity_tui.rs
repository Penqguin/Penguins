use penguins::commands::{Command, Intent, help, matching, parse};
use penguins::config::Config;
use penguins::env::capabilities::{CapabilityKey, CapabilitySource, EnvironmentCapabilities};
use penguins::env::local_cli::desktop::{DesktopOperation, ThemeTarget};
use penguins::env::local_cli::projects::{ProjectIdentity, ProjectOperation};
use penguins::env::local_cli::workflows::{WorkflowOperation, deterministic_signal_id};
use penguins::env::local_cli::{
    LocalCliError, LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult,
    UsageKind, UsageLimitsReport, UsageReport,
};
use penguins::protocol::{
    AttentionState, BranchInfo, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent,
    HubRequest, HubResponse, SidebarProjectNode, SidebarSnapshot, WorkflowSummary,
};
use penguins::theme::Theme;
use penguins::tui::modals::{
    DesktopToolKind, DesktopToolsModal, Modal, ModalOutcome, ModalResult, ProjectOpsModal,
    UsageModal, WorkflowModal,
};
use penguins::tui::sidebar::{WorkflowInspector, WorkflowInspectorAction};
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const NO_COLOR: Theme = Theme { color: false };

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn render_text(
    width: u16,
    height: u16,
    draw: impl FnOnce(&mut ratatui::Frame<'_>, Rect),
) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| draw(f, f.area())).unwrap();
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

struct FakeHubClient {
    requests: Vec<HubRequest>,
    events: VecDeque<HubEvent>,
    next_job_id: u64,
    capabilities: EnvironmentCapabilities,
    projects: Vec<SidebarProjectNode>,
    branches: Vec<BranchInfo>,
    poll_responses: VecDeque<Result<HubResponse, String>>,
    submit_override: Option<Result<HubResponse, String>>,
    default_poll_status: LocalCliJobStatus,
}

impl FakeHubClient {
    fn new(env_id: &str) -> Self {
        let projects = vec![SidebarProjectNode {
            env_id: env_id.to_owned(),
            id: "proj-1".into(),
            title: "Alpha".into(),
            workspace_root: "/work/alpha".into(),
            threads: Vec::new(),
        }];
        Self {
            requests: Vec::new(),
            events: VecDeque::new(),
            next_job_id: 1,
            capabilities: EnvironmentCapabilities::local_unknown(env_id),
            projects,
            branches: vec![
                BranchInfo {
                    name: "main".into(),
                    is_default: true,
                    is_remote: false,
                },
                BranchInfo {
                    name: "origin/feat".into(),
                    is_default: false,
                    is_remote: true,
                },
            ],
            poll_responses: VecDeque::new(),
            submit_override: None,
            default_poll_status: LocalCliJobStatus::Pending,
        }
    }

    fn submitted_cli_ops(&self) -> Vec<&LocalCliOperation> {
        self.requests
            .iter()
            .filter_map(|req| match req {
                HubRequest::SubmitLocalCliJob { op, .. } => Some(op),
                _ => None,
            })
            .collect()
    }

    fn probe_count(&self) -> usize {
        self.submitted_cli_ops()
            .into_iter()
            .filter(|op| matches!(op, LocalCliOperation::ProbeCapabilities))
            .count()
    }

    fn poll_count(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| matches!(r, HubRequest::PollLocalCliJob { .. }))
            .count()
    }
}

impl HubClient for FakeHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        match req {
            HubRequest::GetCapabilities { .. } => {
                Ok(HubResponse::Capabilities(self.capabilities.clone()))
            }
            HubRequest::ListProjects { .. } => Ok(HubResponse::Projects(self.projects.clone())),
            HubRequest::ListBranches { .. } => Ok(HubResponse::Branches(self.branches.clone())),
            HubRequest::GetSidebarSnapshot => Ok(HubResponse::Sidebar(SidebarSnapshot {
                projects: self.projects.clone(),
                ..Default::default()
            })),
            HubRequest::SubmitLocalCliJob { .. } => {
                if let Some(res) = self.submit_override.take() {
                    return res;
                }
                let job_id = self.next_job_id;
                self.next_job_id += 1;
                Ok(HubResponse::LocalCliJobSubmitted { job_id })
            }
            HubRequest::PollLocalCliJob { .. } => {
                if let Some(resp) = self.poll_responses.pop_front() {
                    resp
                } else {
                    Ok(HubResponse::LocalCliJob(self.default_poll_status.clone()))
                }
            }
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(self.events.pop_front())
    }
}

fn new_pane(env_id: &str) -> ThreadPane {
    let cfg = Config {
        mouse: false,
        ..Config::default()
    };
    let mut pane = ThreadPane::new(
        "pane-1".into(),
        env_id.into(),
        None,
        Some("proj-1".into()),
        &cfg,
    );
    pane.projects = vec![SidebarProjectNode {
        env_id: env_id.to_owned(),
        id: "proj-1".into(),
        title: "Alpha".into(),
        workspace_root: "/work/alpha".into(),
        threads: Vec::new(),
    }];
    pane
}

fn probed_caps(env_id: &str) -> EnvironmentCapabilities {
    let mut caps = EnvironmentCapabilities::local_unknown(env_id);
    caps.cli_version = Some("0.1.18-nightly".into());
    caps.server_version = Some("0.1.16".into());
    caps.version_mismatch = true;
    caps.key = Some(CapabilityKey {
        binary_id: "/usr/local/bin/t3".into(),
        base_dir: None,
        server_version: Some("0.1.16".into()),
    });
    caps.workflows.show = CapabilitySource::LocalCli;
    caps.workflows.cancel = CapabilitySource::LocalCli;
    caps.workflows.resume = CapabilitySource::LocalCli;
    caps
}

fn submit_line(pane: &mut ThreadPane, line: &str, client: &mut FakeHubClient) {
    pane.modal = None;
    pane.composer.composer.set_text(line);
    pane.handle_key(key(KeyCode::Enter), client).unwrap();
}

#[test]
fn parity_commands_registered_and_gated() {
    for (cmd_str, expected, no_project_ok) in [
        ("/projects", Command::Projects, true),
        ("/workflows", Command::Workflows, true),
        ("/git", Command::Git, false),
        ("/browser open https://example.com", Command::Browser, true),
        ("/settings", Command::Settings, true),
        ("/theme", Command::Theme, true),
    ] {
        let intent = parse(cmd_str);
        assert!(
            matches!(intent, Intent::Command(def, _) if def.command == expected),
            "failed parse for {cmd_str}"
        );
        assert!(intent.available(true));
        assert_eq!(
            intent.available(false),
            no_project_ok,
            "availability for {cmd_str}"
        );
    }
    assert!(
        matching("/pro", false)
            .iter()
            .any(|d| d.command == Command::Projects)
    );
    assert!(matching("/wf", false).is_empty());
    assert!(
        matching("/wo", false)
            .iter()
            .any(|d| d.command == Command::Workflows)
    );
    assert!(matching("/git", false).is_empty());
    assert!(
        matching("/git", true)
            .iter()
            .any(|d| d.command == Command::Git)
    );
    assert!(
        matching("/theme", false)
            .iter()
            .any(|d| d.command == Command::Theme)
    );
    assert!(!matching("/browser", false)[0].runs_immediately());
    let h = help();
    for needle in [
        "/projects",
        "/workflows",
        "/git",
        "/browser",
        "/settings",
        "/theme",
    ] {
        assert!(h.contains(needle), "help missing {needle}");
    }
}

#[test]
fn projects_remove_keeps_force_unchecked_and_requires_confirmation() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    submit_line(&mut pane, "/projects remove Alpha --force", &mut client);
    assert!(
        client.submitted_cli_ops().is_empty(),
        "must confirm before submitting"
    );
    match pane.modal.as_ref() {
        Some(Modal::ProjectOps(m)) => {
            assert!(m.is_confirming());
            assert_eq!(
                m.remove_force_checked(),
                Some(false),
                "--force must default unchecked"
            );
            let text = render_text(80, 18, |f, r| m.render(r, f, NO_COLOR));
            assert!(text.contains("[ ] --force"));
            assert!(text.contains("Alpha"));
            assert!(text.contains("proj-1"));
            assert!(text.contains("/work/alpha"));
        }
        _ => panic!("expected ProjectOps confirm modal"),
    }

    // Cancel sends zero mutations.
    pane.handle_key(key(KeyCode::Char('n')), &mut client)
        .unwrap();
    assert!(pane.modal.is_none());
    assert!(client.submitted_cli_ops().is_empty());

    // Reopen, explicitly toggle --force with Space, and confirm once.
    submit_line(&mut pane, "/projects remove Alpha --force", &mut client);
    pane.handle_key(key(KeyCode::Char(' ')), &mut client)
        .unwrap();
    match pane.modal.as_ref() {
        Some(Modal::ProjectOps(m)) => assert_eq!(m.remove_force_checked(), Some(true)),
        _ => panic!("expected ProjectOps confirm modal"),
    }
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    let ops = client.submitted_cli_ops();
    assert_eq!(ops.len(), 1);
    match ops[0] {
        LocalCliOperation::Project(op) => match op.as_ref() {
            ProjectOperation::Remove(req) => {
                assert!(req.confirmed);
                assert!(req.force);
                assert_eq!(req.target.project_id, "proj-1");
            }
            _ => panic!("expected Remove"),
        },
        _ => panic!("expected Project op"),
    }

    // Remote blocks remove & rename with zero CLI submits.
    let mut remote_pane = new_pane("ssh-prod");
    let mut remote_client = FakeHubClient::new("ssh-prod");
    submit_line(
        &mut remote_pane,
        "/projects rename Alpha Beta",
        &mut remote_client,
    );
    assert!(remote_client.submitted_cli_ops().is_empty());
    let rendered = render_text(80, 14, |f, r| {
        remote_pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(rendered.contains("local-only"));
}

#[test]
fn workflows_validate_before_submit_confirm_mutations_and_lookup_signal_target() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // Invalid start JSON rejected locally with zero Hub submits.
    submit_line(
        &mut pane,
        r#"/workflows start deploy --input "{bad""#,
        &mut client,
    );
    assert!(client.submitted_cli_ops().is_empty());

    // Invalid signal JSON rejected locally with zero Hub submits.
    submit_line(
        &mut pane,
        r#"/workflows signal run-1 wait-1 "{bad""#,
        &mut client,
    );
    assert!(client.submitted_cli_ops().is_empty());

    // Signal without --asked-at runs read-only Questions first, then opens confirmation with deterministic ID.
    submit_line(
        &mut pane,
        "/workflows signal run-1 approve_gate yes",
        &mut client,
    );
    let ops = client.submitted_cli_ops();
    assert_eq!(ops.len(), 1);
    assert!(matches!(
        ops[0],
        LocalCliOperation::Workflow(op) if matches!(op.as_ref(), WorkflowOperation::Questions(_))
    ));
    let q_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow loading modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: q_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec![
                        "run-1 approve_gate [approval] Deploy? (yes | no) askedAt=2026-12-22T10:00:00Z"
                            .into(),
                    ],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let expected_id = deterministic_signal_id(
        "local",
        "run-1",
        "approve_gate",
        "2026-12-22T10:00:00Z",
        "yes",
    );
    match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => {
            assert!(m.is_confirming());
            let text = render_text(90, 18, |f, r| m.render(r, f, NO_COLOR));
            assert!(text.contains(&expected_id));
            assert!(text.contains("2026-12-22T10:00:00Z"));
        }
        _ => panic!("expected Workflow confirm modal"),
    }
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), 2);
    match client.submitted_cli_ops()[1] {
        LocalCliOperation::Workflow(op) => match op.as_ref() {
            WorkflowOperation::Signal(req) => {
                assert_eq!(req.signal_id, expected_id);
                assert_eq!(req.choice, "yes");
            }
            _ => panic!("expected Signal"),
        },
        _ => panic!("expected Workflow op"),
    }

    // Remote Environment blocks workflows with zero submits.
    let mut remote_pane = new_pane("ssh-prod");
    let mut remote_client = FakeHubClient::new("ssh-prod");
    submit_line(&mut remote_pane, "/workflows list", &mut remote_client);
    assert!(remote_client.submitted_cli_ops().is_empty());
}

#[test]
fn desktop_tools_git_browser_settings_theme_guards() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // /git branches uses ListBranches RPC.
    submit_line(&mut pane, "/git branches", &mut client);
    assert!(
        client
            .requests
            .iter()
            .any(|r| matches!(r, HubRequest::ListBranches { .. }))
    );
    let git_text = render_text(80, 16, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(git_text.contains("main [default]"));
    assert!(git_text.contains("origin/feat [remote]"));

    // /git diff rejects path traversal.
    submit_line(&mut pane, "/git diff ../secret", &mut client);
    assert!(client.submitted_cli_ops().is_empty());

    // /browser setup and unsafe schemes rejected before submit.
    for bad in [
        "/browser setup",
        "/browser open file:///etc/passwd",
        "/browser open javascript:alert(1)",
    ] {
        submit_line(&mut pane, bad, &mut client);
        assert!(
            client.submitted_cli_ops().is_empty(),
            "{bad} must not submit"
        );
    }

    // /browser open https://example.com requires explicit confirmation.
    submit_line(&mut pane, "/browser open https://example.com", &mut client);
    assert!(client.submitted_cli_ops().is_empty());
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert!(matches!(
        client.submitted_cli_ops()[0],
        LocalCliOperation::Desktop { operation, .. }
            if matches!(operation.as_ref(), DesktopOperation::BrowserOpen { url, confirmed: true } if url == "https://example.com")
    ));

    // /settings refuses mutation arguments, allows read-only Status.
    submit_line(&mut pane, "/settings set foo=bar", &mut client);
    assert_eq!(client.submitted_cli_ops().len(), 1);
    submit_line(&mut pane, "/settings", &mut client);
    assert!(matches!(
        client.submitted_cli_ops()[1],
        LocalCliOperation::Desktop { operation, .. }
            if matches!(operation.as_ref(), DesktopOperation::Status)
    ));

    // /theme set requires confirmation.
    submit_line(&mut pane, "/theme set ocean", &mut client);
    assert_eq!(client.submitted_cli_ops().len(), 2);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert!(matches!(
        client.submitted_cli_ops()[2],
        LocalCliOperation::Desktop { operation, .. }
            if matches!(operation.as_ref(), DesktopOperation::ThemeSet { target: ThemeTarget::Id { id }, confirmed: true } if id == "ocean")
    ));

    // Remote blocks /browser, /settings, /theme with zero CLI submits.
    let mut remote_pane = new_pane("ssh-prod");
    let mut remote_client = FakeHubClient::new("ssh-prod");
    for cmd in [
        "/browser open https://example.com",
        "/settings",
        "/theme show",
    ] {
        submit_line(&mut remote_pane, cmd, &mut remote_client);
    }
    assert!(remote_client.submitted_cli_ops().is_empty());
    // /git branches still works read-only over RPC on remote!
    submit_line(&mut remote_pane, "/git branches", &mut remote_client);
    let r_text = render_text(80, 16, |f, r| {
        remote_pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(r_text.contains("main [default]"));
}

#[test]
fn sol_exact_job_id_independent_probe_and_cache_avoid_repeat_probes() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");

    // First /usage open submits 1 probe (id=1) and 1 usage job (id=2).
    submit_line(&mut pane, "/usage limits", &mut client);
    assert_eq!(client.probe_count(), 1);
    let usage_job = match pane.modal.as_ref() {
        Some(Modal::Usage(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Usage modal"),
    };
    assert_ne!(usage_job, 1);

    // Probe failure must NOT clobber the loading Usage job!
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: 1,
            status: LocalCliJobStatus::Failed {
                error: LocalCliError::Io {
                    reason: "probe failed".into(),
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    match pane.modal.as_ref() {
        Some(Modal::Usage(m)) => {
            assert!(m.is_loading());
            assert_eq!(m.active_job_id(), Some(usage_job));
            assert!(m.error_message().is_none());
        }
        _ => panic!("expected Usage modal"),
    }

    // Wrong job_id error and result must be ignored.
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: 999,
            status: LocalCliJobStatus::Failed {
                error: LocalCliError::Io {
                    reason: "stale error".into(),
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    match pane.modal.as_ref() {
        Some(Modal::Usage(m)) => {
            assert!(m.is_loading());
            assert!(m.error_message().is_none());
        }
        _ => panic!("expected Usage modal"),
    }

    // When active_job_id is None (after tab switch before submit finishes), stale update is dropped.
    let mut stale_modal = UsageModal::new(
        "local".into(),
        UsageKind::Limits,
        None,
        None,
        EnvironmentCapabilities::local_unknown("local"),
    );
    stale_modal.set_loading(None);
    pane.modal = Some(Modal::Usage(stale_modal));
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: usage_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Usage(UsageReport::Limits(UsageLimitsReport::default())),
            },
        }),
        &mut client,
    )
    .unwrap();
    match pane.modal.as_ref() {
        Some(Modal::Usage(m)) => {
            assert!(m.is_loading(), "active_job_id=None must drop stale update")
        }
        _ => panic!("expected Usage modal"),
    }

    // When active_job_id is None on an admin modal (Workflow), stale Admin result & error are dropped.
    let mut stale_wf = WorkflowModal::loading("local".into(), probed_caps("local"), "loading...");
    stale_wf.set_loading(None, "loading...");
    pane.modal = Some(Modal::Workflow(stale_wf));
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: 42,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["SHOULD_NOT_APPEAR".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let wf_text = render_text(80, 12, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(!wf_text.contains("SHOULD_NOT_APPEAR"));
    assert!(wf_text.contains("loading..."));

    // Once capabilities are cached, opening multiple modals sends ZERO additional probes.
    client.capabilities = probed_caps("local");
    for cmd in [
        "/usage limits",
        "/projects list",
        "/workflows list",
        "/settings",
        "/theme show",
    ] {
        submit_line(&mut pane, cmd, &mut client);
    }
    assert_eq!(
        client.probe_count(),
        1,
        "cached capabilities must not re-probe per modal"
    );
}

#[test]
fn sol_bounded_poll_recovers_lost_events_and_handles_disconnect_without_retry() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // 1. Lost event on /workflows list recovered by bounded poll.
    submit_line(&mut pane, "/workflows list", &mut client);
    let wf_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow modal"),
    };
    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin {
                lines: vec!["run-42 [running] deploy".into()],
            },
        })));
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);
    assert_eq!(client.poll_count(), 1);
    let rendered = render_text(80, 14, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(rendered.contains("run-42 [running] deploy"));

    // 2. Unauthorized / stale poll response on mutating /theme set fails explicitly with NO resubmission.
    let submits_before = client.submitted_cli_ops().len();
    submit_line(&mut pane, "/theme set midnight", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), submits_before + 1);
    client.poll_responses.push_back(Ok(HubResponse::Error(
        "Unauthorized: token rejected".into(),
    )));
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);
    assert_eq!(
        client.submitted_cli_ops().len(),
        submits_before + 1,
        "must never auto-resubmit"
    );
    let err_text = render_text(80, 16, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(err_text.contains("Unauthorized"));
    assert!(err_text.contains("do not auto-retry"));

    // 3. Disconnected submit clears loading immediately with no retry.
    client.submit_override = Some(Err("connection reset".into()));
    let before_disc = client.submitted_cli_ops().len();
    submit_line(&mut pane, "/settings", &mut client);
    assert_eq!(client.submitted_cli_ops().len(), before_disc + 1);
    let disc_text = render_text(80, 16, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(disc_text.contains("disconnected"));

    // 4. Stalled job times out after bounded wait without resubmission.
    client.default_poll_status = LocalCliJobStatus::Running;
    submit_line(&mut pane, "/workflows list", &mut client);
    let before_timeout = client.submitted_cli_ops().len();
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(25), &mut client);
    assert_eq!(client.submitted_cli_ops().len(), before_timeout);
    let to_text = render_text(80, 16, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(to_text.contains("Timed out"));
    assert!(wf_job > 0);
}

#[test]
fn palette_preserves_draft_and_modals_render_narrow_and_scrollable() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    pane.composer.composer.set_text("my precious unsent draft");
    pane.handle_key(ctrl('p'), &mut client).unwrap();
    // Filter palette to "/projects" and open it, then close with Esc.
    for ch in "projects".chars() {
        pane.handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(matches!(pane.modal, Some(Modal::ProjectOps(_))));
    pane.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert_eq!(pane.composer.composer.text(), "my precious unsent draft");

    // Narrow 40x12 NO_COLOR scrollable rendering check across modals.
    let lines: Vec<String> = (0..30)
        .map(|i| format!("line-{i:02} workflow entry"))
        .collect();
    let mut wf = WorkflowModal::loading("local".into(), probed_caps("local"), "loading");
    wf.set_lines("list", lines.clone(), None, false);
    let top = render_text(40, 12, |f, r| wf.render(r, f, NO_COLOR));
    assert!(top.contains("line-00"));
    assert!(top.contains("CLI 0.1.18-nightly"));
    assert!(matches!(
        wf.handle_key(key(KeyCode::End)),
        ModalOutcome::Continue
    ));
    let bottom = render_text(40, 12, |f, r| wf.render(r, f, NO_COLOR));
    assert!(bottom.contains("line-29"));

    let mut dt = DesktopToolsModal::lines(
        "local".into(),
        Some("proj-1".into()),
        DesktopToolKind::Settings,
        probed_caps("local"),
        lines,
        true,
    );
    let _ = render_text(40, 12, |f, r| dt.render(r, f, NO_COLOR));
    assert_eq!(
        dt.handle_key(key(KeyCode::Char('r'))),
        ModalOutcome::Submit(ModalResult::DesktopToolsAction(
            penguins::tui::modals::DesktopToolsAction::Refresh
        ))
    );

    let pm = ProjectOpsModal::list(
        "local".into(),
        probed_caps("local"),
        vec![ProjectIdentity {
            env_id: "local".into(),
            project_id: "p1".into(),
            title: "Alpha".into(),
            workspace_root: "/work/alpha".into(),
            archived: false,
        }],
    );
    let p_text = render_text(40, 12, |f, r| pm.render(r, f, NO_COLOR));
    assert!(p_text.contains("Alpha"));
}

#[test]
fn workflow_inspector_actions_gated_to_enabled_connected_local_only() {
    let wf = WorkflowSummary {
        env_id: "local".into(),
        id: "run-99".into(),
        title: "Build".into(),
        status: "running".into(),
        attention: AttentionState::Working,
    };
    let snap = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        workflows: vec![wf.clone()],
        ..Default::default()
    };
    let mut insp = WorkflowInspector::from_snapshot(wf.clone(), &snap);
    // Disabled by default (read-only).
    assert!(insp.handle_action_key(key(KeyCode::Char('d'))).is_none());

    // Enabled on connected local row.
    insp.set_local_actions_enabled(true);
    assert_eq!(
        insp.handle_action_key(key(KeyCode::Char('d'))),
        Some(WorkflowInspectorAction::Show {
            env_id: "local".into(),
            run_id: "run-99".into(),
        })
    );
    assert_eq!(
        insp.handle_action_key(key(KeyCode::Char('c'))),
        Some(WorkflowInspectorAction::Cancel {
            env_id: "local".into(),
            run_id: "run-99".into(),
        })
    );
    assert_eq!(
        insp.handle_action_key(key(KeyCode::Char('R'))),
        Some(WorkflowInspectorAction::Resume {
            env_id: "local".into(),
            run_id: "run-99".into(),
        })
    );

    // Disabled on stale / disconnected row.
    let stale_snap = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: false,
            ssh_host: None,
        }],
        workflows: vec![wf.clone()],
        ..Default::default()
    };
    insp.sync_snapshot(&stale_snap);
    assert!(insp.handle_action_key(key(KeyCode::Char('c'))).is_none());

    // Always disabled on remote row.
    let remote_wf = WorkflowSummary {
        env_id: "ssh-1".into(),
        ..wf
    };
    let remote_snap = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "ssh-1".into(),
            label: "Remote".into(),
            kind: EnvironmentKind::Remote,
            connected: true,
            ssh_host: Some("dev".into()),
        }],
        workflows: vec![remote_wf.clone()],
        ..Default::default()
    };
    let mut remote_insp = WorkflowInspector::from_snapshot(remote_wf, &remote_snap);
    remote_insp.set_local_actions_enabled(true);
    assert!(
        remote_insp
            .handle_action_key(key(KeyCode::Char('d')))
            .is_none()
    );
}
