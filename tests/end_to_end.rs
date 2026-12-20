use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::requests::{Request, RequestSnapshot, RequestState};
use penguins::skills::Skill;
use penguins::tmux::{TmuxOutput, TmuxRunner};
use penguins::tui::Sidebar;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Default)]
struct RecordingTmux {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    promoted_threads: Arc<Mutex<Vec<String>>>,
}

impl RecordingTmux {
    fn recorded(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl TmuxRunner for RecordingTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.calls.lock().unwrap().push(owned.clone());
        match args.first().copied() {
            Some("has-session") => Ok(TmuxOutput {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
            }),
            Some("new-window" | "split-window") if args.contains(&"-P") => {
                let stdout = if args.iter().any(|a| a.contains("#{window_id}")) {
                    "@10\t%2\n".into()
                } else {
                    "%2\n".into()
                };
                Ok(TmuxOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            Some("list-windows") => {
                let stdout = if args.iter().any(|a| a.contains("#{window_id}")) {
                    self.promoted_threads
                        .lock()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(i, tid)| format!("@{}\t{tid}", i + 10))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    self.promoted_threads.lock().unwrap().join("\n")
                };
                Ok(TmuxOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            Some("set-option") if args.contains(&"@penguins_thread_id") => {
                if let Some(tid) = args.last() {
                    self.promoted_threads
                        .lock()
                        .unwrap()
                        .push((*tid).to_owned());
                }
                Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                })
            }
            Some("display-message") if args.contains(&"#{window_id}") => Ok(TmuxOutput {
                stdout: "@1\n".into(),
                stderr: String::new(),
                success: true,
            }),
            Some("list-panes") if args.iter().any(|a| a.contains("@penguins_pane_role")) => {
                Ok(TmuxOutput {
                    stdout: "%0\tsidebar\tsidebar\t30\t0\n%1\tthread\tbrowse\t90\t1\n".into(),
                    stderr: String::new(),
                    success: true,
                })
            }
            Some("list-panes") => Ok(TmuxOutput {
                stdout: "penguins\nzsh\ncargo\nssh\n".into(),
                stderr: String::new(),
                success: true,
            }),
            _ => Ok(TmuxOutput {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
            }),
        }
    }
}

struct SharedEnvState {
    summary: EnvironmentSummary,
    projects: Vec<ProjectRecord>,
    threads: HashMap<String, ThreadSnapshotData>,
    request_states: HashMap<String, BTreeMap<String, RequestState>>,
    respond_mode: RespondMode,
    dispatched_responses: Vec<(String, String)>,
    unsubscribed_threads: Vec<String>,
    events: VecDeque<EnvEvent>,
}

#[derive(Clone, Copy)]
enum RespondMode {
    Accept,
    Unconfirmed,
}

struct TestEnv {
    state: Arc<Mutex<SharedEnvState>>,
}

impl TestEnv {
    fn shell_snapshot(state: &SharedEnvState) -> ShellSnapshot {
        let threads = state
            .threads
            .values()
            .map(|snap| ThreadShellRecord {
                meta: snap.meta.clone(),
                pending_request_ids: snap
                    .pending_requests
                    .iter()
                    .map(|r| r.id().to_owned())
                    .collect(),
                queued_count: snap.queued_messages.len(),
                last_run_failed: snap.meta.status == "failed",
            })
            .collect();
        ShellSnapshot {
            projects: state.projects.clone(),
            threads,
            workflows: Vec::new(),
        }
    }
}

impl Environment for TestEnv {
    fn id(&self) -> &str {
        if self.state.lock().unwrap().summary.id == "remote" {
            "remote"
        } else {
            "local"
        }
    }

    fn summary(&self) -> EnvironmentSummary {
        self.state.lock().unwrap().summary.clone()
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        Ok(Self::shell_snapshot(&self.state.lock().unwrap()))
    }

    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .threads
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable(format!("unknown thread {thread_id}")))
    }

    fn pending_requests_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        let state = self.state.lock().unwrap();
        let requests = state
            .threads
            .get(thread_id)
            .map(|t| t.pending_requests.clone())
            .unwrap_or_default();
        let states = state
            .request_states
            .get(thread_id)
            .cloned()
            .unwrap_or_default();
        Ok(RequestSnapshot { requests, states })
    }

    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(Vec::new())
    }

    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        Ok(Vec::new())
    }

    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![BranchInfo {
            name: "main".into(),
            is_default: true,
            is_remote: false,
        }])
    }

    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        let record = ProjectRecord {
            id: "p-new".into(),
            title: "Added".into(),
            workspace_root: path.into(),
            archived: false,
        };
        self.state.lock().unwrap().projects.push(record.clone());
        Ok(record)
    }

    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let id = "t-created".to_owned();
        self.state.lock().unwrap().threads.insert(
            id.clone(),
            ThreadSnapshotData {
                meta: ThreadMeta {
                    env_id: spec.env_id.clone(),
                    thread_id: id.clone(),
                    project_id: spec.project_id.clone(),
                    title: "Created".into(),
                    status: "idle".into(),
                    active_run_id: None,
                    parent_thread_id: None,
                    lineage: Default::default(),
                    worktree_path: None,
                    branch: Some("main".into()),
                    model: spec.model.clone(),
                    runtime_mode: spec.runtime_mode,
                    interaction_mode: spec.interaction_mode,
                    settled: false,
                    updated_at: None,
                },
                project_root: spec.project_root.clone(),
                messages: Vec::new(),
                activity: Vec::new(),
                pending_requests: Vec::new(),
                queued_messages: Vec::new(),
                context_usage: None,
                attention: ThreadAttention::default(),
            },
        );
        Ok(id)
    }

    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: Some("r-1".into()),
            queued: false,
        })
    }

    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn respond_request(
        &mut self,
        thread_id: &str,
        request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        let mut state = self.state.lock().unwrap();
        state
            .dispatched_responses
            .push((thread_id.into(), request_id.into()));
        match state.respond_mode {
            RespondMode::Accept => Ok(()),
            RespondMode::Unconfirmed => Err(EnvironmentError::Unconfirmed(
                "socket dropped mid-flight".into(),
            )),
        }
    }

    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn rename_thread(&mut self, thread_id: &str, title: &str) -> Result<(), EnvironmentError> {
        if let Some(t) = self.state.lock().unwrap().threads.get_mut(thread_id) {
            t.meta.title = title.into();
        }
        Ok(())
    }

    fn archive_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.state.lock().unwrap().threads.remove(thread_id);
        Ok(())
    }

    fn delete_thread(
        &mut self,
        thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        self.state.lock().unwrap().threads.remove(thread_id);
        Ok(())
    }

    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }

    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .unsubscribed_threads
            .push(thread_id.to_owned());
        Ok(())
    }

    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(self.state.lock().unwrap().events.drain(..).collect())
    }
}

fn thread_snap(
    env_id: &str,
    thread_id: &str,
    parent: Option<&str>,
    worktree: Option<&str>,
    pending: Vec<Request>,
) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: env_id.into(),
            thread_id: thread_id.into(),
            project_id: "proj-1".into(),
            title: format!("Thread {thread_id}"),
            status: "idle".into(),
            active_run_id: None,
            parent_thread_id: parent.map(str::to_owned),
            lineage: Default::default(),
            worktree_path: worktree.map(str::to_owned),
            branch: Some("main".into()),
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled: false,
            updated_at: None,
        },
        project_root: "/tmp/penguins-e2e-repo".into(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: pending,
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    }
}

fn unique_socket_path(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("penguins-e2e-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("hub.sock")
}

#[test]
fn end_to_end_hub_sidebar_tmux_triage_and_adr0003_flows() {
    let socket = unique_socket_path("flows");
    let tmux = RecordingTmux::default();

    let req = Request::ApprovalRequest {
        id: "req-1".into(),
        kind: "command".into(),
        prompt: Some("Run tests?".into()),
        reason: None,
        options: None,
    };

    let local_state = Arc::new(Mutex::new(SharedEnvState {
        summary: EnvironmentSummary {
            id: "local".into(),
            label: "Local T3".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        },
        projects: vec![ProjectRecord {
            id: "proj-1".into(),
            title: "Penguins".into(),
            workspace_root: "/tmp/penguins-e2e-repo".into(),
            archived: false,
        }],
        threads: HashMap::from([
            (
                "parent-1".into(),
                thread_snap("local", "parent-1", None, None, Vec::new()),
            ),
            (
                "child-1".into(),
                thread_snap(
                    "local",
                    "child-1",
                    Some("parent-1"),
                    Some("/tmp/penguins-e2e-wt"),
                    vec![req],
                ),
            ),
        ]),
        request_states: HashMap::from([(
            "child-1".into(),
            BTreeMap::from([("req-1".into(), RequestState::Ready)]),
        )]),
        respond_mode: RespondMode::Unconfirmed,
        dispatched_responses: Vec::new(),
        unsubscribed_threads: Vec::new(),
        events: VecDeque::new(),
    }));

    let remote_state = Arc::new(Mutex::new(SharedEnvState {
        summary: EnvironmentSummary {
            id: "remote".into(),
            label: "Remote Box".into(),
            kind: EnvironmentKind::Remote,
            connected: true,
            ssh_host: None,
        },
        projects: vec![ProjectRecord {
            id: "proj-r".into(),
            title: "RemoteApp".into(),
            workspace_root: "/srv/remote".into(),
            archived: false,
        }],
        threads: HashMap::from([(
            "rem-1".into(),
            thread_snap("remote", "rem-1", None, None, Vec::new()),
        )]),
        request_states: HashMap::new(),
        respond_mode: RespondMode::Accept,
        dispatched_responses: Vec::new(),
        unsubscribed_threads: Vec::new(),
        events: VecDeque::new(),
    }));

    let server = Arc::new(
        HubServer::new(
            &socket,
            vec![
                Box::new(TestEnv {
                    state: local_state.clone(),
                }),
                Box::new(TestEnv {
                    state: remote_state.clone(),
                }),
            ],
        )
        .with_tmux("penguins", Box::new(tmux.clone()))
        .with_state_path(None),
    );
    let server_runner = Arc::clone(&server);
    let handle = thread::spawn(move || server_runner.run());

    let mut sidebar_client = loop {
        if let Ok(c) = UnixSocketHubClient::connect(&socket) {
            break c;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let mut pane_client = UnixSocketHubClient::connect(&socket).unwrap();

    // 1. Subscribe Sidebar and ThreadPane, verify subagent Blocked bubbling.
    let HubResponse::Sidebar(snapshot) = sidebar_client
        .request(HubRequest::SubscribeSidebar)
        .unwrap()
    else {
        panic!("expected Sidebar snapshot");
    };
    assert!(
        snapshot
            .projects
            .iter()
            .flat_map(|p| &p.threads)
            .any(|t| t.meta.thread_id == "parent-1" && t.attention.bubbled_blocked)
    );

    let _ = pane_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("parent-1".into()),
            project_id: Some("proj-1".into()),
        })
        .unwrap();

    // 2. Sidebar `b` (NextBlocked) jumps to blocked child and returns parent in expand_ancestors.
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.apply_snapshot(snapshot);
    let _ = sidebar.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        &mut sidebar_client,
    );
    let pane_event = pane_client.poll_event(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        pane_event,
        Some(HubEvent::SwitchPaneTarget {
            env_id,
            thread_id: Some(tid),
            ..
        }) if env_id == "local" && tid == "child-1"
    ));

    // 3. Space peek swaps pane WITHOUT calling tmux select-pane; Enter Open calls select-pane -R.
    let calls_before = tmux.recorded().len();
    assert!(matches!(
        sidebar_client
            .request(HubRequest::SidebarAction(SidebarAction::Peek {
                env_id: "local".into(),
                thread_id: "parent-1".into(),
            }))
            .unwrap(),
        HubResponse::Ok
    ));
    assert!(
        !tmux.recorded()[calls_before..]
            .iter()
            .any(|cmd| cmd.first().map(String::as_str) == Some("select-pane"))
    );

    assert!(matches!(
        sidebar_client
            .request(HubRequest::SidebarAction(SidebarAction::Open {
                env_id: "local".into(),
                thread_id: "parent-1".into(),
            }))
            .unwrap(),
        HubResponse::Ok
    ));
    assert!(
        tmux.recorded()[calls_before..]
            .iter()
            .any(|cmd| cmd.first().map(String::as_str) == Some("select-pane"))
    );

    // 4. ADR-0003: Unconfirmed response preserves Unconfirmed outcome; already-resolved skips dispatch.
    let unconfirmed = pane_client
        .request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: "local".into(),
            thread_id: "child-1".into(),
            request_id: "req-1".into(),
            response: RequestResponse::Decision {
                decision: "accept".into(),
            },
        }))
        .unwrap();
    assert!(matches!(
        unconfirmed,
        HubResponse::RequestOutcome(RequestDispatchResult::Unconfirmed { .. })
    ));

    local_state
        .lock()
        .unwrap()
        .request_states
        .get_mut("child-1")
        .unwrap()
        .insert("req-1".into(), RequestState::Resolved);
    let dispatched_before = local_state.lock().unwrap().dispatched_responses.len();
    let resolved = pane_client
        .request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: "local".into(),
            thread_id: "child-1".into(),
            request_id: "req-1".into(),
            response: RequestResponse::Decision {
                decision: "accept".into(),
            },
        }))
        .unwrap();
    assert_eq!(
        resolved,
        HubResponse::RequestOutcome(RequestDispatchResult::AlreadyResolved)
    );
    assert_eq!(
        local_state.lock().unwrap().dispatched_responses.len(),
        dispatched_before
    );

    // 5. DeferRequest broadcasts SidebarUpdated with muted Deferred state.
    let _ = pane_client
        .request(HubRequest::ThreadCommand(ThreadCommand::DeferRequest {
            env_id: "local".into(),
            thread_id: "child-1".into(),
            request_id: "req-1".into(),
        }))
        .unwrap();
    let mut saw_deferred_update = false;
    for _ in 0..8 {
        match sidebar_client
            .poll_event(Duration::from_millis(200))
            .unwrap()
        {
            Some(HubEvent::SidebarUpdated(snap)) => {
                if snap
                    .projects
                    .iter()
                    .flat_map(|p| &p.threads)
                    .flat_map(|t| &t.children)
                    .any(|c| c.meta.thread_id == "child-1" && c.attention.has_deferred)
                {
                    saw_deferred_update = true;
                    break;
                }
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_deferred_update);

    // 6. OpenShell on local thread promotes window and spawns Companion shell; Split splits pane.
    assert!(matches!(
        sidebar_client
            .request(HubRequest::SidebarAction(SidebarAction::OpenShell {
                env_id: "local".into(),
                thread_id: "child-1".into(),
            }))
            .unwrap(),
        HubResponse::Ok
    ));
    assert!(matches!(
        sidebar_client
            .request(HubRequest::SidebarAction(SidebarAction::Split {
                env_id: "local".into(),
                thread_id: "parent-1".into(),
                vertical: false,
            }))
            .unwrap(),
        HubResponse::Ok
    ));

    // Verify ADR-0005: zero global bind-key mutations across the entire run.
    let all_tmux = tmux.recorded();
    assert!(
        !all_tmux
            .iter()
            .any(|cmd| cmd.first().map(String::as_str) == Some("bind-key"))
    );
    assert!(
        all_tmux
            .iter()
            .any(|cmd| cmd.iter().any(|arg| arg.contains("--socket")))
    );

    // 7. OpenShell on Remote environment without ssh_host returns a clear hint instead of local shell.
    let remote_shell = sidebar_client
        .request(HubRequest::SidebarAction(SidebarAction::OpenShell {
            env_id: "remote".into(),
            thread_id: "rem-1".into(),
        }))
        .unwrap();
    assert!(matches!(remote_shell, HubResponse::Error(msg) if msg.contains("ssh_host")));

    // 8. CheckShellJobs excludes `penguins` and idle `zsh`, reporting active `cargo` + `ssh`.
    let jobs = sidebar_client
        .request(HubRequest::CheckShellJobs {
            env_id: "local".into(),
            thread_id: "child-1".into(),
        })
        .unwrap();
    assert_eq!(
        jobs,
        HubResponse::ShellJobs(vec!["cargo".into(), "ssh".into()])
    );

    // 9. Dedicated Thread panes (`pane_id = "thread-1"`) are NOT clobbered by browse Peek/Open.
    let mut dedicated_client = UnixSocketHubClient::connect(&socket).unwrap();
    let HubResponse::Thread(Some(dedicated_snap)) = dedicated_client
        .request(HubRequest::SubscribeThread {
            pane_id: "thread-1".into(),
            env_id: "local".into(),
            thread_id: Some("child-1".into()),
            project_id: Some("proj-1".into()),
        })
        .unwrap()
    else {
        panic!("expected Thread snapshot for dedicated pane");
    };
    // Hub overlaid TriageEngine's deferred state onto ThreadSnapshotData.
    assert!(dedicated_snap.attention.has_deferred);

    assert!(matches!(
        sidebar_client
            .request(HubRequest::SidebarAction(SidebarAction::Peek {
                env_id: "local".into(),
                thread_id: "parent-1".into(),
            }))
            .unwrap(),
        HubResponse::Ok
    ));
    // Dedicated pane must NOT receive SwitchPaneTarget from browse Peek.
    assert_eq!(
        dedicated_client
            .poll_event(Duration::from_millis(80))
            .unwrap(),
        None
    );

    // 9b. Retargeting a sole watcher from `child-1` to `parent-1` releases `child-1`'s upstream subscription.
    let _ = dedicated_client
        .request(HubRequest::SubscribeThread {
            pane_id: "thread-1".into(),
            env_id: "local".into(),
            thread_id: Some("parent-1".into()),
            project_id: Some("proj-1".into()),
        })
        .unwrap();
    // Browse pane was still on `child-1`; retarget it to `parent-1` too so nobody watches `child-1`.
    let _ = pane_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("parent-1".into()),
            project_id: Some("proj-1".into()),
        })
        .unwrap();
    assert!(
        local_state
            .lock()
            .unwrap()
            .unsubscribed_threads
            .iter()
            .any(|t| t == "child-1"),
        "expected child-1 upstream subscription to be released once unwatched"
    );

    // 10. Clean Hub shutdown removes socket file.
    server.shutdown();
    handle.join().unwrap().unwrap();
    assert!(!socket.exists());
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}
