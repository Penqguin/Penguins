use penguins::config::Config;
use penguins::env::capabilities::{CapabilityKey, CapabilitySource, EnvironmentCapabilities};
use penguins::env::local_cli::desktop::{
    DesktopGitDiffScope, DesktopGitQuery, DesktopOperation, ThemeTarget,
};
use penguins::env::local_cli::projects::{ProjectIdentity, ProjectOperation, ProjectRenameRequest};
use penguins::env::local_cli::workflows::{
    WorkflowListQuery, WorkflowOperation, WorkflowQuestionsQuery, WorkflowRunStatus,
    WorkflowShowQuery, WorkflowWithdrawRequest,
};
use penguins::env::local_cli::{
    LocalCliError, LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult,
};
use penguins::protocol::{
    AttentionState, BranchInfo, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent,
    HubRequest, HubResponse, SidebarProjectNode, SidebarSnapshot, WorkflowSummary,
};
use penguins::theme::Theme;
use penguins::tui::modals::{
    DesktopToolKind, DesktopToolsModal, Modal, ProjectOpsModal, WorkflowModal,
};
use penguins::tui::thread_pane::{PaneFocus, ThreadPane};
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

fn render_all_lines_scrolled(width: u16, height: u16, modal: &mut Modal) -> String {
    let mut collected = String::new();
    collected.push_str(&render_text(width, height, |f, r| {
        modal.render(r, f, NO_COLOR)
    }));
    for _ in 0..30 {
        let _ = modal.handle_key(key(KeyCode::Down));
        collected.push('\n');
        collected.push_str(&render_text(width, height, |f, r| {
            modal.render(r, f, NO_COLOR)
        }));
    }
    collected
}

struct FakeHubClient {
    requests: Vec<HubRequest>,
    events: VecDeque<HubEvent>,
    next_job_id: u64,
    capabilities: EnvironmentCapabilities,
    projects: Vec<SidebarProjectNode>,
    branches: Vec<BranchInfo>,
    poll_responses: VecDeque<Result<HubResponse, String>>,
    default_poll_status: LocalCliJobStatus,
    sidebar_refresh_count: usize,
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
            branches: vec![BranchInfo {
                name: "main".into(),
                is_default: true,
                is_remote: false,
            }],
            poll_responses: VecDeque::new(),
            default_poll_status: LocalCliJobStatus::Pending,
            sidebar_refresh_count: 0,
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
            HubRequest::GetSidebarSnapshot => {
                self.sidebar_refresh_count += 1;
                Ok(HubResponse::Sidebar(SidebarSnapshot {
                    projects: self.projects.clone(),
                    ..Default::default()
                }))
            }
            HubRequest::SubmitLocalCliJob { .. } => {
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
    caps.version_mismatch = false;
    caps.key = Some(CapabilityKey {
        binary_id: "/usr/local/bin/t3".into(),
        base_dir: None,
        server_version: Some("0.1.16".into()),
    });
    caps.workflows.list = CapabilitySource::LocalCli;
    caps.workflows.show = CapabilitySource::LocalCli;
    caps.workflows.questions = CapabilitySource::LocalCli;
    caps.workflows.cancel = CapabilitySource::LocalCli;
    caps.workflows.resume = CapabilitySource::LocalCli;
    caps.desktop.git_read = CapabilitySource::LocalCli;
    caps
}

fn submit_line(pane: &mut ThreadPane, line: &str, client: &mut FakeHubClient) {
    pane.modal = None;
    pane.composer.composer.set_text(line);
    pane.handle_key(key(KeyCode::Enter), client).unwrap();
}

#[test]
fn polled_probe_updates_capability_cache_and_avoids_reprobe() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");

    // Initial /workflows list triggers probe job 1 and workflow job 2.
    submit_line(&mut pane, "/workflows list", &mut client);
    assert_eq!(client.probe_count(), 1);

    let caps = probed_caps("local");
    // Poll responses arrive in order: probe job first, then workflow job.
    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(caps.clone()),
        })));
    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin {
                lines: vec!["run-1 [running] build".into()],
            },
        })));

    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);

    // Even if Hub GetCapabilities returned unknown, the local pane cache MUST now be populated
    // from the polled probe result, so opening another modal issues ZERO additional probes.
    submit_line(&mut pane, "/settings", &mut client);
    assert_eq!(
        client.probe_count(),
        1,
        "polled ProbeCapabilities completion must update local capability cache"
    );
}

#[test]
fn polled_project_mutation_success_refreshes_sidebar_cache() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    submit_line(&mut pane, "/projects rename Alpha Beta", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    let refreshes_before = client.sidebar_refresh_count;

    // Rename succeeds via polling (lost HubEvent).
    client.projects[0].title = "Beta".into();
    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin {
                lines: vec!["Renamed project `Alpha` to `Beta` (proj-1).".into()],
            },
        })));
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);

    assert!(
        client.sidebar_refresh_count > refreshes_before,
        "polled project mutation success must refresh sidebar cache"
    );
    assert_eq!(pane.projects[0].title, "Beta");
}

#[test]
fn polled_mutating_failure_preserves_unconfirmed_flag() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    submit_line(&mut pane, "/theme set solarized", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();

    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Failed {
            error: LocalCliError::Rejected {
                exit_code: Some(1),
                reason: "boom".into(),
            },
        })));
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);

    let rendered = render_text(80, 14, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        rendered.contains("Unconfirmed") || rendered.contains("do not auto-retry"),
        "polled mutating failure must preserve unconfirmed flag:\n{rendered}"
    );
}

#[test]
fn workflow_success_retains_safe_read_refresh_op_and_never_replays_writes() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // 1. Safe read: /workflows list --status running
    submit_line(&mut pane, "/workflows list --status running", &mut client);
    let list_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: list_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["run-1 [running] build".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(
        client.submitted_cli_ops().len(),
        count_before + 1,
        "pressing r after /workflows list success must resubmit the safe read"
    );
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Workflow(op)
            if matches!(op.as_ref(), WorkflowOperation::List(WorkflowListQuery { status: Some(WorkflowRunStatus::Running), .. }))
    ));

    // 2. Safe read: /workflows show run-1
    submit_line(&mut pane, "/workflows show run-1", &mut client);
    let show_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: show_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["run-1 details".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), count_before + 1);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Workflow(op)
            if matches!(op.as_ref(), WorkflowOperation::Show(WorkflowShowQuery { run_id }) if run_id == "run-1")
    ));

    // 3. Safe read: /workflows questions --kind approval
    submit_line(
        &mut pane,
        "/workflows questions --kind approval",
        &mut client,
    );
    let q_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: q_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["no open questions".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), count_before + 1);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Workflow(op)
            if matches!(op.as_ref(), WorkflowOperation::Questions(WorkflowQuestionsQuery { kind: Some(k) }) if k == "approval")
    ));

    // 4. Write op: /workflows cancel run-1 -> r must NEVER replay the write!
    submit_line(&mut pane, "/workflows cancel run-1", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    let cancel_job = match pane.modal.as_ref() {
        Some(Modal::Workflow(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected Workflow modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: cancel_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["cancelled run-1".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(
        client.submitted_cli_ops().len(),
        count_before,
        "pressing r after a workflow mutation must NEVER replay the write"
    );
}

#[test]
fn esc_keeps_tracking_running_mutation_and_reports_outcome_without_stealing_focus() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // 1. Running mutation dismissed with Esc, then succeeds via HubEvent -> toast + sidebar refresh, no focus steal.
    submit_line(&mut pane, "/projects rename Alpha Renamed", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    let rename_job = match pane.modal.as_ref() {
        Some(Modal::ProjectOps(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected ProjectOps loading modal"),
    };
    pane.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(pane.modal.is_none());
    assert_eq!(pane.focus, PaneFocus::Composer);
    pane.composer.composer.set_text("unsent draft survives");

    let refreshes_before = client.sidebar_refresh_count;
    client.projects[0].title = "Renamed".into();
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: rename_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["Renamed project `Alpha` to `Renamed` (proj-1).".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    assert!(pane.modal.is_none(), "must not reopen modal or steal focus");
    assert_eq!(pane.focus, PaneFocus::Composer);
    assert_eq!(pane.composer.composer.text(), "unsent draft survives");
    assert!(
        client.sidebar_refresh_count > refreshes_before,
        "detached project mutation success must refresh sidebar"
    );
    let toast = pane.toast().expect("must report detached mutation outcome");
    assert!(
        toast.to_ascii_lowercase().contains("rename") || toast.contains("Renamed"),
        "unexpected toast: {toast}"
    );

    // 2. Running mutation dismissed with Esc, then fails/times out via poll -> reports uncertainty, no auto-retry, no modal reopen.
    submit_line(&mut pane, "/theme set midnight", &mut client);
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    let submits_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(pane.modal.is_none());

    // Even if user opens /usage, the detached mutation must still be tracked!
    submit_line(&mut pane, "/usage limits", &mut client);
    assert!(matches!(pane.modal, Some(Modal::Usage(_))));
    let submits_after_usage = client.submitted_cli_ops().len();

    client.default_poll_status = LocalCliJobStatus::Running;
    pane.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(25), &mut client);
    assert_eq!(
        client.submitted_cli_ops().len(),
        submits_after_usage,
        "must never auto-retry detached mutation"
    );
    assert!(
        submits_before < submits_after_usage,
        "sanity check: usage job submitted"
    );
    assert!(
        matches!(pane.modal, Some(Modal::Usage(_))),
        "detached error must not clobber active /usage modal"
    );
    let toast = pane
        .toast()
        .expect("must report detached mutation uncertainty");
    assert!(
        toast.to_ascii_lowercase().contains("unconfirmed"),
        "expected unconfirmed uncertainty in toast, got: {toast}"
    );
}

#[test]
fn git_status_and_diff_wire_through_backend_local_cli_git_query() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // 1. /git status
    submit_line(&mut pane, "/git status", &mut client);
    let op = client
        .submitted_cli_ops()
        .pop()
        .expect("must submit git status");
    assert!(
        matches!(
            op,
            LocalCliOperation::Git(q)
                if matches!(q.as_ref(), DesktopGitQuery::Status { project_id } if project_id == "proj-1")
        ),
        "expected LocalCliOperation::Git(Status), got {op:?}"
    );
    let status_job = match pane.modal.as_ref() {
        Some(Modal::DesktopTools(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected DesktopTools loading modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: status_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec![
                        "git status [proj-1] branch=main clean=false".into(),
                        "M  src/lib.rs".into(),
                    ],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let status_text = render_text(80, 14, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        status_text.contains("git status [proj-1] branch=main clean=false")
            && status_text.contains("M src/lib.rs"),
        "{status_text}"
    );
    assert!(!status_text.contains("not yet exposed"), "{status_text}");

    // Refresh (r) resubmits Status query.
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), count_before + 1);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Git(q) if matches!(q.as_ref(), DesktopGitQuery::Status { .. })
    ));

    // 2. /git diff staged --stat src/lib.rs
    submit_line(&mut pane, "/git diff staged --stat src/lib.rs", &mut client);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Git(q)
            if matches!(
                q.as_ref(),
                DesktopGitQuery::Diff {
                    project_id,
                    scope: DesktopGitDiffScope::Staged,
                    path: Some(p),
                    stat_only: true,
                } if project_id == "proj-1" && p == "src/lib.rs"
            )
    ));

    // 3. /git diff head
    submit_line(&mut pane, "/git diff head", &mut client);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Git(q)
            if matches!(
                q.as_ref(),
                DesktopGitQuery::Diff {
                    project_id,
                    scope: DesktopGitDiffScope::Head,
                    path: None,
                    stat_only: false,
                } if project_id == "proj-1"
            )
    ));
    let head_job = match pane.modal.as_ref() {
        Some(Modal::DesktopTools(m)) => m.active_job_id().unwrap(),
        _ => panic!("expected DesktopTools loading modal"),
    };
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: head_job,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin {
                    lines: vec!["diff --git a/x b/x".into()],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    // Pressing r preserves Head scope!
    let count_before = client.submitted_cli_ops().len();
    pane.handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), count_before + 1);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Git(q)
            if matches!(
                q.as_ref(),
                DesktopGitQuery::Diff {
                    scope: DesktopGitDiffScope::Head,
                    ..
                }
            )
    ));

    // 4. Remote still blocks /git status and /git diff with ZERO LocalCliOperation::Git submits.
    let mut remote_pane = new_pane("ssh-prod");
    let mut remote_client = FakeHubClient::new("ssh-prod");
    submit_line(&mut remote_pane, "/git status", &mut remote_client);
    submit_line(&mut remote_pane, "/git diff staged", &mut remote_client);
    assert!(remote_client.submitted_cli_ops().is_empty());
}

#[test]
fn confirmations_show_full_targets_without_truncation() {
    let caps = probed_caps("local");

    // 1. DesktopToolsModal BrowserOpen with >256 char URL (no spaces).
    let long_url = format!("https://example.com/{}-ENDURLMARKER", "segment_".repeat(38));
    assert!(long_url.len() > 300);
    let op = DesktopOperation::BrowserOpen {
        url: long_url.clone(),
        confirmed: false,
    };
    let confirm = op.confirmation().unwrap();
    let mut dt_modal = Modal::DesktopTools(DesktopToolsModal::confirm(
        "local".into(),
        Some("proj-1".into()),
        DesktopToolKind::BrowserOpen,
        caps.clone(),
        op,
        confirm,
    ));
    let dt_text = render_all_lines_scrolled(44, 14, &mut dt_modal);
    assert!(
        dt_text.contains("ENDURLMARKER"),
        "full browser URL target must be visible without truncation:\n{dt_text}"
    );
    assert!(
        !dt_text.contains("segment_..."),
        "URL target must not be truncated with ellipsis:\n{dt_text}"
    );

    // 2. DesktopToolsModal ThemeSet file path > 256 chars.
    let long_path = format!("/themes/{}/CUSTOMTHEMEEND.json", "nested_dir_".repeat(26));
    assert!(long_path.len() > 280);
    let theme_op = DesktopOperation::ThemeSet {
        target: ThemeTarget::File {
            path: long_path.clone(),
            id: Some("my-theme-id-END".into()),
        },
        confirmed: false,
    };
    let theme_confirm = theme_op.confirmation().unwrap();
    let mut theme_modal = Modal::DesktopTools(DesktopToolsModal::confirm(
        "local".into(),
        Some("proj-1".into()),
        DesktopToolKind::Theme,
        caps.clone(),
        theme_op,
        theme_confirm,
    ));
    let theme_text = render_all_lines_scrolled(44, 14, &mut theme_modal);
    assert!(
        theme_text.contains("CUSTOMTHEMEEND.json") && theme_text.contains("my-theme-id-END"),
        "full theme target must be visible without truncation:\n{theme_text}"
    );

    // 3. ProjectOpsModal ConfirmRename with long id and workspace_root.
    let long_id = "proj-very-long-identifier-1234567890-IDEND";
    let long_root = "/Users/example/extremely/deep/workspace/directory/structure/ROOTEND";
    let proj = ProjectIdentity {
        env_id: "local".into(),
        project_id: long_id.into(),
        title: "VeryLongProjectTitleTITLEEND".into(),
        workspace_root: long_root.into(),
        archived: false,
    };
    let rename_op =
        ProjectOperation::Rename(ProjectRenameRequest::new(proj.clone(), "NewTitleNEWEND"));
    let mut pm_rename = Modal::ProjectOps(ProjectOpsModal::confirm_rename(
        "local".into(),
        caps.clone(),
        rename_op,
    ));
    let rename_text = render_all_lines_scrolled(36, 14, &mut pm_rename);
    assert!(
        rename_text.contains("IDEND")
            && rename_text.contains("ROOTEND")
            && rename_text.contains("NEWEND"),
        "rename confirmation must show full ID, Root, and new title without truncation:\n{rename_text}"
    );

    // 4. ProjectOpsModal ConfirmRemove with long title, id, and root.
    let mut pm_remove = Modal::ProjectOps(ProjectOpsModal::confirm_remove(
        "local".into(),
        caps.clone(),
        proj,
        true,
    ));
    let remove_text = render_all_lines_scrolled(36, 14, &mut pm_remove);
    assert!(
        remove_text.contains("TITLEEND")
            && remove_text.contains("IDEND")
            && remove_text.contains("ROOTEND"),
        "remove confirmation must show full Title, ID, and Root without truncation:\n{remove_text}"
    );

    // 5. WorkflowModal Confirm with long env_id and summary line.
    let mut wf_confirm = Modal::Workflow(WorkflowModal::confirm(
        "local-env-long-name-ENVEND".into(),
        caps,
        WorkflowOperation::Show(WorkflowShowQuery::new("run-1")),
        vec!["Run ID: run-abcdefghijklmnopqrstuvwxyz-RUNEND".into()],
        "Confirm test.",
        None,
    ));
    let wf_text = render_all_lines_scrolled(32, 12, &mut wf_confirm);
    assert!(
        wf_text.contains("ENVEND") && wf_text.contains("RUNEND"),
        "workflow confirmation must show full env and target without truncation:\n{wf_text}"
    );
}

#[test]
fn docked_sidebar_workflow_inspector_enables_and_consumes_local_actions() {
    let wf = WorkflowSummary {
        env_id: "local".into(),
        id: "run-77".into(),
        title: "Deploy".into(),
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
        workflows: vec![wf],
        ..Default::default()
    };
    let mut sidebar = penguins::tui::sidebar::Sidebar::new(&Config::default());
    sidebar.apply_snapshot(snap);
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // Capabilities lookup enables local workflow actions in docked Sidebar.
    sidebar.refresh_workflow_capabilities(&mut client);
    let idx = sidebar
        .rows
        .iter()
        .position(|r| matches!(r, penguins::tui::sidebar::SidebarRow::Workflow(_)))
        .unwrap();
    sidebar.selected = idx;

    // 1. Show action (`d`) opens WorkflowModal and retains safe refresh op (`r`) across poll.
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    let insp_text = render_text(72, 22, |f, r| sidebar.render(f, r));
    assert!(
        insp_text.contains("d show") && insp_text.contains("c cancel"),
        "enabled docked inspector must show actions:\n{insp_text}"
    );
    sidebar
        .handle_key(key(KeyCode::Char('d')), &mut client)
        .unwrap();
    let action = sidebar
        .take_workflow_action()
        .expect("docked inspector must emit Show action");
    assert_eq!(
        action,
        penguins::tui::sidebar::WorkflowInspectorAction::Show {
            env_id: "local".into(),
            run_id: "run-77".into(),
        }
    );
    sidebar.open_workflow_action(action, &mut client);
    assert!(matches!(sidebar.modal, Some(Modal::Workflow(_))));
    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin {
                lines: vec!["run-77 details".into()],
            },
        })));
    sidebar.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);
    let show_text = render_text(60, 14, |f, r| {
        sidebar.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(show_text.contains("run-77 details"), "{show_text}");
    let count_before = client.submitted_cli_ops().len();
    sidebar
        .handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    assert_eq!(
        client.submitted_cli_ops().len(),
        count_before + 1,
        "r in docked WorkflowModal must refresh safe Show op"
    );
    sidebar.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(sidebar.modal.is_none());

    // 2. Cancel action (`c`) confirms first, submits once, and keeps tracking after Esc.
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('c')), &mut client)
        .unwrap();
    let cancel_action = sidebar
        .take_workflow_action()
        .expect("docked inspector must emit Cancel action");
    let before_confirm = client.submitted_cli_ops().len();
    sidebar.open_workflow_action(cancel_action, &mut client);
    assert_eq!(
        client.submitted_cli_ops().len(),
        before_confirm,
        "Cancel must require explicit confirmation before submit"
    );
    sidebar
        .handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), before_confirm + 1);
    sidebar.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(sidebar.modal.is_none());

    client
        .poll_responses
        .push_back(Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Failed {
            error: LocalCliError::Rejected {
                exit_code: Some(1),
                reason: "already finished".into(),
            },
        })));
    sidebar.poll_local_cli_jobs_at(Instant::now() + Duration::from_secs(1), &mut client);
    assert!(sidebar.modal.is_none());
    let toast = sidebar.toast().expect("docked detached cancel must toast");
    assert!(
        toast.to_ascii_lowercase().contains("unconfirmed"),
        "expected unconfirmed toast, got: {toast}"
    );
}

#[test]
fn workflows_withdraw_requires_and_captures_asked_at_from_questions() {
    let mut pane = new_pane("local");
    let mut client = FakeHubClient::new("local");
    client.capabilities = probed_caps("local");

    // 1. Missing --asked-at fails locally with actionable help pointing to /workflows questions.
    submit_line(
        &mut pane,
        "/workflows withdraw run-1 approve_gate",
        &mut client,
    );
    assert!(client.submitted_cli_ops().is_empty());
    let err_text = render_text(80, 12, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        err_text.contains("--asked-at") && err_text.contains("/workflows questions"),
        "missing --asked-at error should guide user to /workflows questions:\n{err_text}"
    );

    // 2. Usage help requires --asked-at.
    submit_line(&mut pane, "/workflows withdraw run-1", &mut client);
    assert!(client.submitted_cli_ops().is_empty());
    let usage_text = render_text(80, 12, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        usage_text.contains("--asked-at <ts>"),
        "withdraw usage must mark --asked-at <ts> required:\n{usage_text}"
    );

    // 3. /workflows questions displays usable askedAt=<ts> intact even on narrow terminals.
    submit_line(&mut pane, "/workflows questions", &mut client);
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
                        "run-1 approve_gate [approval] Deploy? (yes | no) askedAt=2026-12-22T10:00:00.000Z"
                            .into(),
                    ],
                },
            },
        }),
        &mut client,
    )
    .unwrap();
    let q_wide = render_text(100, 10, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        q_wide.contains("askedAt=2026-12-22T10:00:00.000Z"),
        "questions list must display copy-pasteable askedAt timestamp:\n{q_wide}"
    );
    let q_text = render_text(40, 14, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    let q_flat: String = q_text
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '╭' | '╮' | '╰' | '╯' | '─'))
        .collect();
    assert!(
        q_flat.contains("askedAt=2026-12-22T10:00:00.000Z"),
        "questions list must display full askedAt timestamp on narrow terminals:\n{q_text}"
    );

    // 4. Withdraw with --asked-at confirms full target and submits captured expected_asked_at.
    let before_withdraw = client.submitted_cli_ops().len();
    submit_line(
        &mut pane,
        "/workflows withdraw run-1 approve_gate --asked-at 2026-12-22T10:00:00.000Z --reason superseded",
        &mut client,
    );
    assert_eq!(client.submitted_cli_ops().len(), before_withdraw);
    let confirm_text = render_text(80, 16, |f, r| {
        pane.modal.as_ref().unwrap().render(r, f, NO_COLOR)
    });
    assert!(
        confirm_text.contains("2026-12-22T10:00:00.000Z")
            && confirm_text.contains("approve_gate")
            && confirm_text.contains("superseded"),
        "withdraw confirmation must show full target & timestamp:\n{confirm_text}"
    );
    pane.handle_key(key(KeyCode::Char('y')), &mut client)
        .unwrap();
    assert_eq!(client.submitted_cli_ops().len(), before_withdraw + 1);
    assert!(matches!(
        client.submitted_cli_ops().last().unwrap(),
        LocalCliOperation::Workflow(op)
            if matches!(
                op.as_ref(),
                WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
                    run_id,
                    wait,
                    expected_asked_at: Some(ts),
                    reason: Some(r),
                }) if run_id == "run-1"
                    && wait == "approve_gate"
                    && ts == "2026-12-22T10:00:00.000Z"
                    && r == "superseded"
            )
    ));
}
