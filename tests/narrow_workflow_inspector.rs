use penguins::config::Config;
use penguins::env::capabilities::{CapabilityKey, CapabilitySource, EnvironmentCapabilities};
use penguins::env::local_cli::{
    LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult,
};
use penguins::protocol::{
    AttentionState, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest,
    HubResponse, SidebarSnapshot, SidebarToggleMode, WorkflowSummary,
};
use penguins::tui::sidebar::SidebarRow;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};
use std::time::Duration;

struct Client {
    snapshot: SidebarSnapshot,
    caps: EnvironmentCapabilities,
    requests: Vec<HubRequest>,
}

impl HubClient for Client {
    fn request(&mut self, request: HubRequest) -> Result<HubResponse, String> {
        let response = match &request {
            HubRequest::GetSidebarSnapshot => HubResponse::Sidebar(self.snapshot.clone()),
            HubRequest::GetCapabilities { .. } => HubResponse::Capabilities(self.caps.clone()),
            HubRequest::SubmitLocalCliJob { .. } => HubResponse::LocalCliJobSubmitted { job_id: 1 },
            _ => HubResponse::Ok,
        };
        self.requests.push(request);
        Ok(response)
    }

    fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn setup(env: &str, kind: EnvironmentKind) -> (ThreadPane, Client) {
    setup_with_unknown_caps(env, kind, false)
}

fn setup_with_unknown_caps(
    env: &str,
    kind: EnvironmentKind,
    unknown: bool,
) -> (ThreadPane, Client) {
    let snapshot = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: env.into(),
            label: env.into(),
            kind,
            connected: true,
            ssh_host: None,
        }],
        workflows: vec![WorkflowSummary {
            env_id: env.into(),
            id: "run-1".into(),
            title: "Deploy".into(),
            status: "running".into(),
            attention: AttentionState::Working,
        }],
        ..Default::default()
    };
    let mut caps = EnvironmentCapabilities::local_unknown("local");
    caps.key = Some(CapabilityKey {
        binary_id: "/test/t3".into(),
        base_dir: None,
        server_version: None,
    });
    caps.workflows.show = CapabilitySource::LocalCli;
    caps.workflows.cancel = CapabilitySource::LocalCli;
    caps.workflows.resume = CapabilitySource::LocalCli;
    if unknown {
        caps = EnvironmentCapabilities::local_unknown("local");
    }
    let mut pane = ThreadPane::new("pane".into(), env.into(), None, None, &Config::default());
    let mut terminal = Terminal::new(TestBackend::new(70, 25)).unwrap();
    terminal.draw(|f| pane.render(f, f.area())).unwrap();
    let mut client = Client {
        snapshot,
        caps,
        requests: vec![],
    };
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    let sidebar = pane.left_sidebar_overlay.as_mut().unwrap();
    sidebar.selected = sidebar
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::Workflow(_)))
        .unwrap();
    (pane, client)
}

fn press(pane: &mut ThreadPane, client: &mut Client, code: KeyCode) {
    pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), client)
        .unwrap();
}

#[test]
fn first_open_uses_local_capabilities_without_running_workflow() {
    let (mut pane, mut client) = setup("local", EnvironmentKind::Local);
    press(&mut pane, &mut client, KeyCode::Enter);
    assert!(
        pane.left_sidebar_overlay
            .as_ref()
            .unwrap()
            .inspected_workflow()
            .unwrap()
            .can_trigger_local_actions()
    );
    assert!(
        !client
            .requests
            .iter()
            .any(|r| matches!(r, HubRequest::SubmitLocalCliJob { .. }))
    );
    press(&mut pane, &mut client, KeyCode::Char('d'));
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SubmitLocalCliJob {
            op: LocalCliOperation::Workflow(_),
            ..
        }
    )));
}

#[test]
fn remote_inspection_cannot_trigger_local_actions() {
    let (mut pane, mut client) = setup("ssh", EnvironmentKind::Remote);
    press(&mut pane, &mut client, KeyCode::Enter);
    assert!(
        !pane
            .left_sidebar_overlay
            .as_ref()
            .unwrap()
            .inspected_workflow()
            .unwrap()
            .can_trigger_local_actions()
    );
    press(&mut pane, &mut client, KeyCode::Char('d'));
    assert!(
        !client
            .requests
            .iter()
            .any(|r| matches!(r, HubRequest::SubmitLocalCliJob { .. }))
    );
}

#[test]
fn probe_completion_enables_an_already_open_inspector() {
    let (_, known) = setup("local", EnvironmentKind::Local);
    let (mut pane, mut client) = setup_with_unknown_caps("local", EnvironmentKind::Local, true);
    press(&mut pane, &mut client, KeyCode::Enter);
    assert!(
        !pane
            .left_sidebar_overlay
            .as_ref()
            .unwrap()
            .inspected_workflow()
            .unwrap()
            .can_trigger_local_actions()
    );
    assert_eq!(
        client
            .requests
            .iter()
            .filter(|r| matches!(
                r,
                HubRequest::SubmitLocalCliJob {
                    op: LocalCliOperation::ProbeCapabilities,
                    ..
                }
            ))
            .count(),
        1
    );
    pane.apply_hub_event(
        HubEvent::LocalCliJobUpdated(LocalCliJobUpdate {
            env_id: "local".into(),
            job_id: 1,
            status: LocalCliJobStatus::Completed {
                result: LocalCliResult::Capabilities(known.caps),
            },
        }),
        &mut client,
    )
    .unwrap();
    assert!(
        pane.left_sidebar_overlay
            .as_ref()
            .unwrap()
            .inspected_workflow()
            .unwrap()
            .can_trigger_local_actions()
    );
    assert_eq!(
        client
            .requests
            .iter()
            .filter(|r| matches!(r, HubRequest::SubmitLocalCliJob { .. }))
            .count(),
        1
    );
}

#[test]
fn local_row_actions_use_row_environment_when_another_pane_is_focused() {
    let (mut pane, mut client) = setup("local", EnvironmentKind::Local);
    pane.env_id = "ssh".into();
    press(&mut pane, &mut client, KeyCode::Enter);
    press(&mut pane, &mut client, KeyCode::Char('d'));
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SubmitLocalCliJob {
            env_id,
            op: LocalCliOperation::Workflow(_),
        } if env_id == "local"
    )));
}
