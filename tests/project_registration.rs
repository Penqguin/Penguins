use penguins::config::Config;
use penguins::env::local::LocalEnvironment;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
};
use penguins::files::{paths_refer_to_same_dir, resolve_project_directory};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::state::WorkspaceState;
use penguins::tui::modals::{ModalOutcome, ModalResult, ProjectModalChoice, ProjectPickerModal};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, accept};

static PROCESS_ENV_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct HomeGuard {
    prev: Option<std::ffi::OsString>,
}

impl HomeGuard {
    fn set(path: &Path) -> Self {
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", path) };
        Self { prev }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

struct CwdGuard {
    prev: PathBuf,
}

impl CwdGuard {
    fn set(path: &Path) -> Self {
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(path).unwrap();
        Self { prev }
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev);
    }
}

fn canon(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn type_and_enter(pane: &mut ThreadPane, client: &mut dyn HubClient, text: &str) {
    pane.composer.set_draft(text);
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), client)
        .unwrap();
}

fn make_pane(temp: &TempDir) -> ThreadPane {
    ThreadPane::new_with_state(
        "pane-1".into(),
        "local".into(),
        None,
        None,
        &Config::default(),
        WorkspaceState::for_path(temp.path().join("state.json")),
    )
}

#[derive(Default)]
struct FakeEnvState {
    projects: Vec<ProjectRecord>,
    added_paths: Vec<String>,
    fail_add: Option<String>,
    fail_next_shell_after_add: Option<String>,
    omit_from_shell_on_add: bool,
    shell_fetches: usize,
}

struct FakeEnv {
    id: String,
    kind: EnvironmentKind,
    state: Arc<Mutex<FakeEnvState>>,
}

impl FakeEnv {
    fn new(id: &str, kind: EnvironmentKind, state: Arc<Mutex<FakeEnvState>>) -> Self {
        Self {
            id: id.into(),
            kind,
            state,
        }
    }
}

impl Environment for FakeEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: self.id.clone(),
            kind: self.kind,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        let mut st = self.state.lock().unwrap();
        st.shell_fetches += 1;
        if let Some(reason) = st.fail_next_shell_after_add.take() {
            return Err(EnvironmentError::Transport(reason));
        }
        Ok(ShellSnapshot {
            projects: st.projects.clone(),
            threads: vec![],
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, _thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        Err(EnvironmentError::Unavailable("unused".into()))
    }
    fn pending_requests_snapshot(
        &mut self,
        _thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        Err(EnvironmentError::Unavailable("unused".into()))
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![])
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        let mut st = self.state.lock().unwrap();
        st.added_paths.push(path.to_owned());
        if let Some(reason) = st.fail_add.clone() {
            return Err(EnvironmentError::Rejected(reason));
        }
        let rec = ProjectRecord {
            id: format!("p-{}", st.projects.len() + 1),
            title: Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Project")
                .into(),
            workspace_root: path.to_owned(),
            archived: false,
        };
        if !st.omit_from_shell_on_add {
            st.projects.push(rec.clone());
        }
        Ok(rec)
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Err(EnvironmentError::Unsupported("unused".into()))
    }
    fn send_message(&mut self, _: &str, _: &str) -> Result<SendResult, EnvironmentError> {
        Err(EnvironmentError::Unsupported("unused".into()))
    }
    fn interrupt_turn(&mut self, _: &str, _: &str, _: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _: &str,
        _: &str,
        _: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(&mut self, _: &str, _: &ModelSelection) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_runtime_mode(&mut self, _: &str, _: RuntimeMode) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _: &str,
        _: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn rename_thread(&mut self, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn archive_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn delete_thread(&mut self, _: &str, _: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn edit_queued_message(&mut self, _: &str, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(&mut self, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn subscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn poll_events(&mut self, _: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(vec![])
    }
}

struct MockHubClient {
    requests: Vec<HubRequest>,
    responses: VecDeque<Result<HubResponse, String>>,
}

impl HubClient for MockHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req);
        self.responses.pop_front().unwrap_or(Ok(HubResponse::Ok))
    }
    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

#[test]
fn resolve_project_directory_supports_spaces_tilde_relative_quotes_and_rejects_invalid() {
    let _lock = PROCESS_ENV_LOCK.lock().unwrap();
    let root = TempDir::new("penguins-proj-path");
    let home = root.path().join("home dir");
    let spaced = home.join("My Projects/Cool App");
    let sibling = root.path().join("sibling app");
    let link_to_dir = root.path().join("app link");
    let file_path = root.path().join("not a dir.txt");
    let link_to_file = root.path().join("file link");
    let broken_link = root.path().join("broken link");

    std::fs::create_dir_all(&spaced).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(&file_path, b"hello").unwrap();
    symlink(&spaced, &link_to_dir).unwrap();
    symlink(&file_path, &link_to_file).unwrap();
    symlink(root.path().join("missing"), &broken_link).unwrap();

    let _home = HomeGuard::set(&home);
    let spaced_canon = canon(&spaced);
    let sibling_canon = canon(&sibling);
    let padded = root.path().join("sibling app ");
    std::fs::create_dir(&padded).unwrap();
    let resolved = resolve_project_directory("'sibling app '", Some(root.path())).unwrap();
    assert_eq!(
        resolve_project_directory(&resolved, None).unwrap(),
        canon(&padded)
    );
    let home_canon = canon(&home);

    assert_eq!(resolve_project_directory("~", None).unwrap(), home_canon);
    assert_eq!(resolve_project_directory("~/", None).unwrap(), home_canon);
    assert_eq!(resolve_project_directory("~//", None).unwrap(), home_canon);
    assert_eq!(
        resolve_project_directory("~/My Projects/Cool App", None).unwrap(),
        spaced_canon
    );
    assert_eq!(
        resolve_project_directory(&format!("  {}  ", spaced.display()), None).unwrap(),
        spaced_canon
    );
    assert_eq!(
        resolve_project_directory(&format!("\"{}\"", spaced.display()), None).unwrap(),
        spaced_canon
    );
    assert_eq!(
        resolve_project_directory(&format!("'{}'", spaced.display()), None).unwrap(),
        spaced_canon
    );
    assert_eq!(
        resolve_project_directory("./My Projects/Cool App/", Some(&home)).unwrap(),
        spaced_canon
    );
    assert_eq!(
        resolve_project_directory("../sibling app", Some(&home)).unwrap(),
        sibling_canon
    );
    assert_eq!(
        resolve_project_directory(link_to_dir.to_str().unwrap(), None).unwrap(),
        spaced_canon
    );
    assert!(paths_refer_to_same_dir(
        &format!("{}/", spaced.display()),
        link_to_dir.to_str().unwrap()
    ));

    assert!(
        resolve_project_directory("", None)
            .unwrap_err()
            .contains("empty")
    );
    assert!(
        resolve_project_directory("   ", None)
            .unwrap_err()
            .contains("empty")
    );
    assert!(
        resolve_project_directory("~otheruser/app", None)
            .unwrap_err()
            .contains("Unsupported home prefix")
    );
    assert!(
        resolve_project_directory(root.path().join("nope").to_str().unwrap(), None)
            .unwrap_err()
            .contains("does not exist")
    );
    assert!(
        resolve_project_directory(file_path.to_str().unwrap(), None)
            .unwrap_err()
            .contains("Not a directory")
    );
    assert!(
        resolve_project_directory(link_to_file.to_str().unwrap(), None)
            .unwrap_err()
            .contains("Not a directory")
    );
    assert!(
        resolve_project_directory(broken_link.to_str().unwrap(), None)
            .unwrap_err()
            .contains("does not exist")
    );
}

#[test]
fn thread_pane_add_project_handles_args_cwd_picker_errors_and_refresh_fallback() {
    let _lock = PROCESS_ENV_LOCK.lock().unwrap();
    let root = TempDir::new("penguins-pane-add");
    let home = root.path().join("home");
    let cwd_dir = root.path().join("current dir");
    let spaced = home.join("Space App");
    let rel_dir = cwd_dir.join("nested app");
    let link = root.path().join("cwd-link");
    std::fs::create_dir_all(&spaced).unwrap();
    std::fs::create_dir_all(&rel_dir).unwrap();
    symlink(&cwd_dir, &link).unwrap();

    let _home = HomeGuard::set(&home);
    let _cwd = CwdGuard::set(&cwd_dir);
    let cwd_canon = canon(&cwd_dir);
    let spaced_canon = canon(&spaced);
    let rel_canon = canon(&rel_dir);

    let env_state = Arc::new(Mutex::new(FakeEnvState::default()));
    let mut client = StandaloneHubClient::new(Box::new(FakeEnv::new(
        "local",
        EnvironmentKind::Local,
        Arc::clone(&env_state),
    )));
    let mut pane = make_pane(&root);

    // Invalid path sends no RPC and shows validation error.
    type_and_enter(&mut pane, &mut client, "/add-project ./missing");
    assert!(pane.toast().unwrap().contains("does not exist"));
    assert!(env_state.lock().unwrap().added_paths.is_empty());

    // No-argument /add-project preserves cwd and refreshes project list.
    type_and_enter(&mut pane, &mut client, "/add-project");
    assert_eq!(
        env_state.lock().unwrap().added_paths,
        vec![cwd_canon.clone()]
    );
    assert!(pane.projects.iter().any(|p| p.workspace_root == cwd_canon));
    assert!(pane.toast().unwrap().contains("Registered project"));

    // ~ path with spaces registers canonical path and refreshes.
    type_and_enter(&mut pane, &mut client, "/add-project ~/Space App");
    assert!(
        pane.projects
            .iter()
            .any(|p| p.workspace_root == spaced_canon)
    );

    // Relative path with spaces via /project <path>.
    type_and_enter(&mut pane, &mut client, "/project ./nested app");
    assert!(pane.projects.iter().any(|p| p.workspace_root == rel_canon));

    // Hub/Standalone error does not claim success.
    env_state.lock().unwrap().fail_add = Some("disk full".into());
    type_and_enter(&mut pane, &mut client, "/add-project ./nested app");
    assert!(
        pane.toast()
            .unwrap()
            .contains("Failed to register project: disk full")
    );
    env_state.lock().unwrap().fail_add = None;

    // Picker matches canonical path in same env, but still offers RegisterCwd for a different env.
    let mut same_env_picker = ProjectPickerModal::new(
        pane.projects.clone(),
        "local".into(),
        link.to_string_lossy().into_owned(),
    );
    let outcome = same_env_picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        ModalOutcome::Submit(ModalResult::Project(ProjectModalChoice::Open { ref env_id, .. }))
            if env_id == "local"
    ));

    let mut other_env_picker = ProjectPickerModal::new(
        vec![SidebarProjectNode {
            env_id: "remote".into(),
            id: "r1".into(),
            title: "Remote".into(),
            workspace_root: cwd_canon.clone(),
            threads: vec![],
        }],
        "local".into(),
        cwd_canon.clone(),
    );
    let outcome = other_env_picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        ModalOutcome::Submit(ModalResult::Project(ProjectModalChoice::RegisterCwd { ref env_id, .. }))
            if env_id == "local"
    ));

    // Selecting RegisterCwd from the open /project picker uses the same validation, error, and refresh path.
    let picker_state = Arc::new(Mutex::new(FakeEnvState {
        fail_add: Some("picker denied".into()),
        ..Default::default()
    }));
    let mut picker_client = StandaloneHubClient::new(Box::new(FakeEnv::new(
        "local",
        EnvironmentKind::Local,
        Arc::clone(&picker_state),
    )));
    type_and_enter(&mut pane, &mut picker_client, "/project");
    pane.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut picker_client,
    )
    .unwrap();
    assert!(
        pane.toast()
            .unwrap()
            .contains("Failed to register project: picker denied")
    );
    assert!(pane.projects.is_empty());

    picker_state.lock().unwrap().fail_add = None;
    type_and_enter(&mut pane, &mut picker_client, "/project");
    pane.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut picker_client,
    )
    .unwrap();
    assert!(pane.toast().unwrap().contains("Registered project"));
    assert!(pane.projects.iter().any(|p| p.workspace_root == cwd_canon));

    // Fallback ListProjects preserves other environments when GetSidebarSnapshot is stale/fails.
    pane.projects = vec![SidebarProjectNode {
        env_id: "remote".into(),
        id: "r1".into(),
        title: "Remote".into(),
        workspace_root: "/srv/remote".into(),
        threads: vec![],
    }];
    let mut mock = MockHubClient {
        requests: vec![],
        responses: VecDeque::from([
            Ok(HubResponse::Ok),
            Ok(HubResponse::Sidebar(SidebarSnapshot::default())),
            Ok(HubResponse::Projects(vec![SidebarProjectNode {
                env_id: "local".into(),
                id: "p-local".into(),
                title: "Space App".into(),
                workspace_root: spaced_canon.clone(),
                threads: vec![],
            }])),
            Ok(HubResponse::Error("snapshot unavailable".into())),
        ]),
    };
    type_and_enter(&mut pane, &mut mock, "/add-project ~/Space App");
    assert!(
        pane.projects
            .iter()
            .any(|p| p.env_id == "remote" && p.id == "r1")
    );
    assert!(
        pane.projects
            .iter()
            .any(|p| p.env_id == "local" && p.workspace_root == spaced_canon)
    );
    assert!(pane.toast().unwrap().contains("Registered project"));

    // Unexpected response never claims success.
    let mut unexpected = MockHubClient {
        requests: vec![],
        responses: VecDeque::from([Ok(HubResponse::Pong)]),
    };
    type_and_enter(&mut pane, &mut unexpected, "/add-project ~/Space App");
    assert!(pane.toast().unwrap().contains("unexpected Hub response"));

    // Missing from refreshed list warns instead of claiming success.
    let mut missing = MockHubClient {
        requests: vec![],
        responses: VecDeque::from([
            Ok(HubResponse::Ok),
            Ok(HubResponse::Sidebar(SidebarSnapshot::default())),
            Ok(HubResponse::Projects(vec![])),
        ]),
    };
    type_and_enter(&mut pane, &mut missing, "/add-project ~/Space App");
    assert!(pane.toast().unwrap().contains("was not confirmed"));
}

#[test]
fn standalone_and_hub_report_refresh_errors_and_missing_projects() {
    let root = TempDir::new("penguins-hub-standalone-add");
    let proj_dir = root.path().join("My Repo");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_canon = canon(&proj_dir);

    // Standalone: invalid path rejected without calling add_project.
    let st = Arc::new(Mutex::new(FakeEnvState::default()));
    let mut standalone = StandaloneHubClient::new(Box::new(FakeEnv::new(
        "local",
        EnvironmentKind::Local,
        Arc::clone(&st),
    )));
    let err = standalone
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: root.path().join("missing").to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert!(matches!(err, HubResponse::Error(msg) if msg.contains("does not exist")));
    assert!(st.lock().unwrap().added_paths.is_empty());

    // Standalone: refresh failure surfaces error.
    st.lock().unwrap().fail_next_shell_after_add = Some("shell offline".into());
    let err = standalone
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: proj_dir.to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert!(matches!(err, HubResponse::Error(msg) if msg.contains("failed to refresh")));

    // Standalone: omitted from refreshed shell surfaces error.
    let st2 = Arc::new(Mutex::new(FakeEnvState {
        omit_from_shell_on_add: true,
        ..Default::default()
    }));
    let mut standalone2 = StandaloneHubClient::new(Box::new(FakeEnv::new(
        "local",
        EnvironmentKind::Local,
        Arc::clone(&st2),
    )));
    let err = standalone2
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: proj_dir.to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert!(matches!(err, HubResponse::Error(msg) if msg.contains("not found in the refreshed")));

    // Hub: validates, refreshes, broadcasts SidebarUpdated, and reports refresh/omission errors.
    let sock_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!("pg-{sock_nanos}.sock"));
    let hub_state = Arc::new(Mutex::new(FakeEnvState::default()));
    let remote_state = Arc::new(Mutex::new(FakeEnvState::default()));
    let server = HubServer::new(
        &sock_path,
        vec![
            Box::new(FakeEnv::new(
                "local",
                EnvironmentKind::Local,
                Arc::clone(&hub_state),
            )),
            Box::new(FakeEnv::new(
                "remote",
                EnvironmentKind::Remote,
                Arc::clone(&remote_state),
            )),
        ],
    );
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let mut client = UnixSocketHubClient::connect(&sock_path).unwrap();
    assert!(matches!(
        client.request(HubRequest::SubscribeSidebar).unwrap(),
        HubResponse::Sidebar(_)
    ));

    // Remote rejected as read-only before filesystem check.
    let remote_err = client
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "remote".into(),
            path: "/nonexistent/remote".into(),
        }))
        .unwrap();
    assert!(matches!(remote_err, HubResponse::Error(msg) if msg.contains("read-only")));

    // Local valid path succeeds, updates Hub snapshot, and emits SidebarUpdated.
    let ok = client
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: proj_dir.to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert_eq!(ok, HubResponse::Ok);
    let ev = client
        .poll_event(Duration::from_millis(200))
        .unwrap()
        .expect("SidebarUpdated should be broadcast");
    assert!(
        matches!(ev, HubEvent::SidebarUpdated(snap) if snap.projects.iter().any(|p| p.workspace_root == proj_canon))
    );

    // Local refresh failure returns Error instead of Ok.
    hub_state.lock().unwrap().fail_next_shell_after_add = Some("refresh boom".into());
    let refresh_err = client
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: proj_dir.to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert!(matches!(refresh_err, HubResponse::Error(msg) if msg.contains("refresh boom")));

    // Local omitted project returns Error instead of Ok.
    hub_state.lock().unwrap().projects.clear();
    hub_state.lock().unwrap().omit_from_shell_on_add = true;
    let omit_err = client
        .request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "local".into(),
            path: proj_dir.to_string_lossy().into_owned(),
        }))
        .unwrap();
    assert!(
        matches!(omit_err, HubResponse::Error(msg) if msg.contains("not found in the refreshed"))
    );

    assert_eq!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    );
    worker.join().unwrap();
}

fn read_text_json(socket: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Value {
    loop {
        if let Message::Text(text) = socket.read().unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

#[test]
fn local_environment_add_project_validates_reuses_existing_and_confirms_via_shell() {
    let root = TempDir::new("penguins-local-add");
    let proj_dir = root.path().join("Cool Project");
    let existing_dir = root.path().join("Already Registered");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::create_dir_all(&existing_dir).unwrap();
    let proj_canon = canon(&proj_dir);
    let existing_canon = canon(&existing_dir);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let proj_for_server = proj_canon.clone();
    let existing_for_server = existing_canon.clone();

    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut socket = accept(tcp).unwrap();

        // 1. Initial subscribeShell for existing_dir check -> already contains existing_dir.
        let req1 = read_text_json(&mut socket);
        assert_eq!(req1["tag"], "orchestration.subscribeShell");
        let id1 = req1["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": id1,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": {
                            "projects": [{"id":"p-exist","title":"Already Registered","workspaceRoot": existing_for_server}],
                            "threads": [],
                            "workflows": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ack1 = read_text_json(&mut socket);

        // 2. Second add_project (proj_dir): unsubscribes previous shell stream, fetches shell (absent).
        let int1 = read_text_json(&mut socket);
        assert_eq!(int1["_tag"], "Interrupt");
        let req2 = read_text_json(&mut socket);
        assert_eq!(req2["tag"], "orchestration.subscribeShell");
        let id2 = req2["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": id2,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": {
                            "projects": [{"id":"p-exist","title":"Already Registered","workspaceRoot": existing_for_server}],
                            "threads": [],
                            "workflows": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ack2 = read_text_json(&mut socket);

        // Expect project.create with canonical workspaceRoot, return sequence-only ack.
        let cmd = read_text_json(&mut socket);
        assert_eq!(cmd["tag"], "projects.mutate");
        assert_eq!(cmd["payload"]["type"], "project.create");
        assert_eq!(cmd["payload"]["workspaceRoot"], proj_for_server);
        assert_eq!(cmd["payload"]["title"], "Cool Project");
        assert!(cmd["payload"].get("createdAt").is_none());
        let cmd_id = cmd["id"].as_str().unwrap().to_owned();
        let created_id = cmd["payload"]["projectId"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": cmd_id,
                    "exit": {"_tag": "Success", "value": {"sequence": 7}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        // Confirming subscribeShell returns the created project.
        let int2 = read_text_json(&mut socket);
        assert_eq!(int2["_tag"], "Interrupt");
        let req3 = read_text_json(&mut socket);
        assert_eq!(req3["tag"], "orchestration.subscribeShell");
        let id3 = req3["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": id3,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": {
                            "projects": [
                                {"id":"p-exist","title":"Already Registered","workspaceRoot": existing_for_server},
                                {"id": created_id, "title":"Cool Project", "workspaceRoot": proj_for_server}
                            ],
                            "threads": [],
                            "workflows": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ack3 = read_text_json(&mut socket);
    });

    let mut env =
        LocalEnvironment::connect_to("local", "Local", format!("http://{addr}"), "test-token")
            .unwrap();

    // Invalid path rejected before any RPC frame.
    let bad = env.add_project(root.path().join("missing").to_str().unwrap());
    assert!(matches!(bad, Err(EnvironmentError::Rejected(msg)) if msg.contains("does not exist")));

    // Existing project reused without project.create.
    let reused = env
        .add_project(&format!("{}/", existing_dir.display()))
        .unwrap();
    assert_eq!(reused.id, "p-exist");
    assert_eq!(reused.workspace_root, existing_canon);

    // New project created and confirmed via follow-up subscribeShell.
    let created = env.add_project(proj_dir.to_str().unwrap()).unwrap();
    assert_eq!(created.workspace_root, proj_canon);
    assert_eq!(created.title, "Cool Project");

    server.join().unwrap();
}
