#[cfg(unix)]
mod unix_tests {
    use penguins::env::local_cli::desktop::{DesktopGitConfig, DesktopGitQuery, DesktopOperation};
    use penguins::env::local_cli::integration::run_trusted_local_git_query;
    use penguins::env::local_cli::projects::{
        ProjectIdentity, ProjectOperation, ProjectRemoveRequest, ProjectRenameRequest,
    };
    use penguins::env::local_cli::workflows::{
        WorkflowListQuery, WorkflowOperation, WorkflowQuestionsQuery, WorkflowSignalRequest,
    };
    use penguins::env::local_cli::{
        LocalCliAdapter, LocalCliConfig, LocalCliError, LocalCliJobStatus, LocalCliOperation,
        LocalCliResult,
    };
    use penguins::env::{
        EnvEvent, Environment, EnvironmentError, ProjectRecord, ReconcileShellSnapshot, SendResult,
        ShellSnapshot, ThreadShellRecord,
    };
    use penguins::hub::client::UnixSocketHubClient;
    use penguins::hub::server::HubServer;
    use penguins::protocol::{
        BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, HubClient, HubRequest,
        HubResponse, InteractionMode, ModelCatalogEntry, ModelSelection, RequestResponse,
        RuntimeMode, ThreadSnapshotData,
    };
    use penguins::requests::RequestSnapshot;
    use penguins::skills::Skill;
    use penguins::tui::standalone::StandaloneHubClient;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "penguins-lcli-int-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fake_t3(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("t3");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn wait_adapter_job(
        adapter: &LocalCliAdapter,
        job_id: u64,
        timeout: Duration,
    ) -> LocalCliJobStatus {
        let deadline = Instant::now() + timeout;
        loop {
            match adapter
                .poll("local", EnvironmentKind::Local, job_id)
                .unwrap()
            {
                s @ (LocalCliJobStatus::Completed { .. } | LocalCliJobStatus::Failed { .. }) => {
                    return s;
                }
                LocalCliJobStatus::Pending | LocalCliJobStatus::Running => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for job {job_id}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn wait_client_job(
        client: &mut dyn HubClient,
        env_id: &str,
        job_id: u64,
        timeout: Duration,
    ) -> LocalCliJobStatus {
        let deadline = Instant::now() + timeout;
        loop {
            match client
                .request(HubRequest::PollLocalCliJob {
                    env_id: env_id.into(),
                    job_id,
                })
                .unwrap()
            {
                HubResponse::LocalCliJob(
                    s @ (LocalCliJobStatus::Completed { .. } | LocalCliJobStatus::Failed { .. }),
                ) => return s,
                HubResponse::LocalCliJob(
                    LocalCliJobStatus::Pending | LocalCliJobStatus::Running,
                ) => {
                    assert!(Instant::now() < deadline, "timed out polling job {job_id}");
                    thread::sleep(Duration::from_millis(15));
                }
                other => panic!("unexpected poll response: {other:?}"),
            }
        }
    }

    #[derive(Clone)]
    struct SharedMockState {
        projects: Arc<Mutex<Vec<ProjectRecord>>>,
        archived_threads: Arc<Mutex<Option<Vec<ThreadShellRecord>>>>,
        invalid_titles: Arc<Mutex<Vec<String>>>,
        fetch_calls: Arc<AtomicUsize>,
        reconcile_calls: Arc<AtomicUsize>,
    }

    struct MockEnv {
        id: String,
        kind: EnvironmentKind,
        state: SharedMockState,
        emit_reconnect: Arc<AtomicBool>,
    }

    impl MockEnv {
        fn local(projects: Vec<ProjectRecord>) -> (Self, SharedMockState) {
            let state = SharedMockState {
                projects: Arc::new(Mutex::new(projects)),
                archived_threads: Arc::new(Mutex::new(None)),
                invalid_titles: Arc::new(Mutex::new(Vec::new())),
                fetch_calls: Arc::new(AtomicUsize::new(0)),
                reconcile_calls: Arc::new(AtomicUsize::new(0)),
            };
            (
                Self {
                    id: "local".into(),
                    kind: EnvironmentKind::Local,
                    state: state.clone(),
                    emit_reconnect: Arc::new(AtomicBool::new(false)),
                },
                state,
            )
        }

        fn remote(id: &str) -> Self {
            Self {
                id: id.into(),
                kind: EnvironmentKind::Remote,
                state: SharedMockState {
                    projects: Arc::new(Mutex::new(Vec::new())),
                    archived_threads: Arc::new(Mutex::new(None)),
                    invalid_titles: Arc::new(Mutex::new(Vec::new())),
                    fetch_calls: Arc::new(AtomicUsize::new(0)),
                    reconcile_calls: Arc::new(AtomicUsize::new(0)),
                },
                emit_reconnect: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Environment for MockEnv {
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
            self.state.fetch_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ShellSnapshot {
                projects: self.state.projects.lock().unwrap().clone(),
                threads: Vec::new(),
                workflows: Vec::new(),
            })
        }
        fn fetch_shell_for_reconcile(
            &mut self,
        ) -> Result<ReconcileShellSnapshot, EnvironmentError> {
            self.state.reconcile_calls.fetch_add(1, Ordering::SeqCst);
            let shell = self.fetch_shell()?;
            let archived_threads = self.state.archived_threads.lock().unwrap().clone();
            let projects_invalid_title = self.state.invalid_titles.lock().unwrap().clone();
            Ok(ReconcileShellSnapshot {
                shell,
                archived_error: archived_threads
                    .is_none()
                    .then(|| "missing archivedThreads".into()),
                archived_threads,
                projects_invalid_title,
                projects_error: None,
                threads_error: None,
            })
        }
        fn fetch_thread(&mut self, _: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
            Err(EnvironmentError::Unsupported("mock".into()))
        }
        fn pending_requests_snapshot(
            &mut self,
            _: &str,
        ) -> Result<RequestSnapshot, EnvironmentError> {
            Err(EnvironmentError::Unsupported("mock".into()))
        }
        fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_skills(
            &mut self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<Skill>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_branches(&mut self, _: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn add_project(&mut self, _: &str) -> Result<ProjectRecord, EnvironmentError> {
            Err(EnvironmentError::Unsupported("mock".into()))
        }
        fn create_thread(&mut self, _: &CreateThreadSpec) -> Result<String, EnvironmentError> {
            Err(EnvironmentError::Unsupported("mock".into()))
        }
        fn send_message(&mut self, _: &str, _: &str) -> Result<SendResult, EnvironmentError> {
            Err(EnvironmentError::Unsupported("mock".into()))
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
        fn edit_queued_message(
            &mut self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), EnvironmentError> {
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
            if self.emit_reconnect.swap(false, Ordering::SeqCst) {
                return Ok(vec![EnvEvent::ConnectionChanged {
                    connected: true,
                    message: Some("reconnected".into()),
                }]);
            }
            Ok(Vec::new())
        }
    }

    fn start_hub(
        dir: &Path,
        envs: Vec<Box<dyn Environment>>,
        adapter: Arc<LocalCliAdapter>,
    ) -> (PathBuf, Arc<HubServer>, thread::JoinHandle<()>) {
        let sock = dir.join("hub.sock");
        let server = Arc::new(
            HubServer::new(&sock, envs)
                .with_state_path(None)
                .with_local_cli(adapter),
        );
        let run_srv = server.clone();
        let handle = thread::spawn(move || {
            let _ = run_srv.run();
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sock.exists() {
            assert!(Instant::now() < deadline, "hub socket failed to appear");
            thread::sleep(Duration::from_millis(10));
        }
        (sock, server, handle)
    }

    fn project_record(id: &str, title: &str, root: &Path, archived: bool) -> ProjectRecord {
        ProjectRecord {
            id: id.into(),
            title: title.into(),
            workspace_root: root.display().to_string(),
            archived,
        }
    }

    #[test]
    fn project_mutation_runs_fresh_shell_before_and_after_and_rejects_stale_or_unconfirmed() {
        let dir = TempDir::new("proj-hub");
        let repo = dir.path().join("alpha");
        fs::create_dir_all(&repo).unwrap();
        let count_file = dir.path().join("spawns");
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"echo x >> '{}'
echo "accepted stdout ignored"
exit 0"#,
                count_file.display()
            ),
        );
        let adapter = Arc::new(LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        }));

        let initial = project_record("proj-1", "Alpha", &repo, false);
        let (env, state) = MockEnv::local(vec![initial.clone()]);
        let mut client = StandaloneHubClient::new(Box::new(env)).with_local_cli(adapter);

        let stale = ProjectOperation::Rename(
            ProjectRenameRequest::new(
                ProjectIdentity::from_record(
                    "local",
                    &project_record("proj-1", "Wrong", &repo, false),
                ),
                "Beta",
            )
            .with_confirmed(true),
        );
        let err = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(stale)),
            })
            .unwrap();
        assert!(matches!(err, HubResponse::Error(_)));
        assert!(!count_file.exists(), "stale project op must not spawn t3");

        let before = state.fetch_calls.load(Ordering::SeqCst);
        let rename = ProjectOperation::Rename(
            ProjectRenameRequest::new(ProjectIdentity::from_record("local", &initial), "Beta")
                .with_confirmed(true),
        );
        let HubResponse::LocalCliJobSubmitted { job_id } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(rename)),
            })
            .unwrap()
        else {
            panic!("expected job submitted");
        };
        assert_eq!(state.fetch_calls.load(Ordering::SeqCst), before + 1);
        let status = wait_client_job(&mut client, "local", job_id, Duration::from_secs(3));
        assert!(matches!(
            status,
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));
        assert_eq!(state.fetch_calls.load(Ordering::SeqCst), before + 2);
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Confirmed rename reconciles to Admin lines when fresh shell reflects the new title.
        let rename_ok = ProjectOperation::Rename(
            ProjectRenameRequest::new(ProjectIdentity::from_record("local", &initial), "Beta")
                .with_confirmed(true),
        );
        let HubResponse::LocalCliJobSubmitted { job_id: rn_job } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(rename_ok)),
            })
            .unwrap()
        else {
            panic!("expected rename submitted");
        };
        thread::sleep(Duration::from_millis(60));
        state.projects.lock().unwrap()[0].title = "Beta".into();
        let rn_status = wait_client_job(&mut client, "local", rn_job, Duration::from_secs(3));
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin { lines },
        } = rn_status
        else {
            panic!("expected reconciled rename Admin result, got {rn_status:?}");
        };
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Renamed project `Alpha` to `Beta`"))
        );

        // 1. Removal without `archivedThreads` reconciliation data fails closed as Unconfirmed.
        let updated = project_record("proj-1", "Beta", &repo, false);
        let remove = ProjectOperation::Remove(
            ProjectRemoveRequest::new(ProjectIdentity::from_record("local", &updated))
                .with_confirmed(true),
        );
        let rec_before = state.reconcile_calls.load(Ordering::SeqCst);
        let HubResponse::LocalCliJobSubmitted { job_id: rm_job } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(remove.clone())),
            })
            .unwrap()
        else {
            panic!("expected remove submitted");
        };
        thread::sleep(Duration::from_millis(60));
        state.projects.lock().unwrap().clear();
        let rm_status = wait_client_job(&mut client, "local", rm_job, Duration::from_secs(3));
        assert!(
            matches!(
                rm_status,
                LocalCliJobStatus::Failed {
                    error: LocalCliError::Unconfirmed { .. }
                }
            ),
            "expected Unconfirmed without archivedThreads reconciliation, got {rm_status:?}"
        );
        assert_eq!(state.reconcile_calls.load(Ordering::SeqCst), rec_before + 1);

        // 2. Removal with remaining archived thread for target project fails closed.
        state.projects.lock().unwrap().push(updated.clone());
        *state.archived_threads.lock().unwrap() = Some(vec![ThreadShellRecord {
            meta: penguins::protocol::ThreadMeta {
                env_id: "local".into(),
                thread_id: "t-arch".into(),
                project_id: "proj-1".into(),
                title: "Archived".into(),
                status: "idle".into(),
                active_run_id: None,
                model: None,
                runtime_mode: RuntimeMode::FullAccess,
                interaction_mode: InteractionMode::Default,
                branch: None,
                worktree_path: None,
                updated_at: Some("2026-12-22T00:00:00Z".into()),
                parent_thread_id: None,
                lineage: penguins::protocol::ThreadLineage::default(),
                settled: true,
            },
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        }]);
        let HubResponse::LocalCliJobSubmitted { job_id: rm_arch } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(remove.clone())),
            })
            .unwrap()
        else {
            panic!("expected remove-arch submitted");
        };
        thread::sleep(Duration::from_millis(60));
        state.projects.lock().unwrap().clear();
        let rm_arch_status = wait_client_job(&mut client, "local", rm_arch, Duration::from_secs(3));
        assert!(
            matches!(
                rm_arch_status,
                LocalCliJobStatus::Failed {
                    error: LocalCliError::Unconfirmed { .. }
                }
            ),
            "expected Unconfirmed when archived thread remains, got {rm_arch_status:?}"
        );

        // 3. Removal succeeds once archivedThreads is present and has zero target threads.
        state.projects.lock().unwrap().push(updated.clone());
        *state.archived_threads.lock().unwrap() = Some(Vec::new());
        let HubResponse::LocalCliJobSubmitted { job_id: rm_ok } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(remove)),
            })
            .unwrap()
        else {
            panic!("expected remove-ok submitted");
        };
        thread::sleep(Duration::from_millis(60));
        state.projects.lock().unwrap().clear();
        let rm_ok_status = wait_client_job(&mut client, "local", rm_ok, Duration::from_secs(3));
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin { lines },
        } = rm_ok_status
        else {
            panic!("expected reconciled removal Admin result, got {rm_ok_status:?}");
        };
        assert!(lines.iter().any(|l| l.contains("Removed project `Beta`")));

        // 4. Rename with missing/invalid title reported by reconcile snapshot fails closed.
        state.projects.lock().unwrap().push(updated.clone());
        state.invalid_titles.lock().unwrap().push("proj-1".into());
        let rename_bad = ProjectOperation::Rename(
            ProjectRenameRequest::new(ProjectIdentity::from_record("local", &updated), "Gamma")
                .with_confirmed(true),
        );
        let HubResponse::LocalCliJobSubmitted { job_id: rn_bad } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Project(Box::new(rename_bad)),
            })
            .unwrap()
        else {
            panic!("expected rename-bad submitted");
        };
        thread::sleep(Duration::from_millis(60));
        state.projects.lock().unwrap()[0].title = "Gamma".into();
        let rn_bad_status = wait_client_job(&mut client, "local", rn_bad, Duration::from_secs(3));
        assert!(
            matches!(
                rn_bad_status,
                LocalCliJobStatus::Failed {
                    error: LocalCliError::Unconfirmed { .. }
                }
            ),
            "expected Unconfirmed on invalid project title, got {rn_bad_status:?}"
        );
    }

    #[test]
    fn workflow_signal_rechecks_omits_json_and_reconciles_and_rejects_stale() {
        let dir = TempDir::new("wf-signal");
        let args_log = dir.path().join("wf.log");
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"printf '%s\n' "$*" >> '{}'
case "$2" in
  show)
    echo '{{"run":{{"runId":"r1","workflow":"wf","version":1,"status":"waiting","pauses":0,"retired":false,"startedAt":"2026-12-22T00:00:00Z","updatedAt":"2026-12-22T00:00:00Z"}},"steps":[]}}'
    ;;
  questions)
    echo '[{{"runId":"r1","name":"approve","request":{{"title":"Go?","choices":["yes","no"]}},"askedAt":"2026-12-22T00:00:01Z"}}]'
    ;;
  signal)
    echo "Delivered."
    ;;
  list)
    echo '[{{"runId":"r1","workflow":"wf","version":1,"status":"waiting","pauses":0,"retired":false,"startedAt":"2026-12-22T00:00:00Z","updatedAt":"2026-12-22T00:00:00Z"}}]'
    echo "pass --before r0 for older runs" >&2
    ;;
  *)
    exit 1
    ;;
esac"#,
                args_log.display()
            ),
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });

        let stale = WorkflowOperation::Signal(WorkflowSignalRequest {
            run_id: "r1".into(),
            wait: "approve".into(),
            asked_at: "2026-12-22T99:99:99Z".into(),
            choice: "yes".into(),
            signal_id: "sig-stale".into(),
        });
        let j1 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Workflow(Box::new(stale)),
            )
            .unwrap();
        let j1_status = wait_adapter_job(&adapter, j1, Duration::from_secs(3));
        assert!(
            matches!(
                j1_status,
                LocalCliJobStatus::Failed {
                    error: LocalCliError::Rejected { .. }
                }
            ),
            "expected Rejected for stale signal, got {j1_status:?}"
        );
        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(
            !logged.contains("signal"),
            "stale signal must not invoke signal command"
        );

        let ok_sig = WorkflowOperation::Signal(WorkflowSignalRequest {
            run_id: "r1".into(),
            wait: "approve".into(),
            asked_at: "2026-12-22T00:00:01Z".into(),
            choice: "yes".into(),
            signal_id: "sig-ok".into(),
        });
        let j2 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Workflow(Box::new(ok_sig)),
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin { lines },
        } = wait_adapter_job(&adapter, j2, Duration::from_secs(3))
        else {
            panic!("expected completed workflow signal");
        };
        assert!(lines.iter().any(|l| l.contains("delivered")));
        let log_after = fs::read_to_string(&args_log).unwrap();
        let sig_line = log_after
            .lines()
            .find(|l| l.starts_with("workflow signal "))
            .unwrap();
        assert!(!sig_line.contains("--json"), "signal must NOT pass --json");
        assert!(sig_line.contains("--id sig-ok"));

        let j3 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Workflow(Box::new(WorkflowOperation::List(
                    WorkflowListQuery::default(),
                ))),
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin { lines },
        } = wait_adapter_job(&adapter, j3, Duration::from_secs(3))
        else {
            panic!("expected workflow list admin lines");
        };
        assert!(lines.iter().any(|l| l.contains("--before r0")));

        let _ = WorkflowQuestionsQuery::default();
    }

    #[test]
    fn desktop_resolves_trusted_cwd_from_hub_and_rejects_unregistered_or_remote() {
        let dir = TempDir::new("desktop");
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let cwd_log = dir.path().join("cwd.log");
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"pwd > '{}'
echo '{{"service":{{"supported":true,"installed":true,"installedVersion":"0.1.18"}},"connect":{{"enabled":false}},"lan":{{"enabled":false}},"token":"sk-should-not-leak"}}'"#,
                cwd_log.display()
            ),
        );
        let adapter = Arc::new(LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        }));
        let projects = vec![
            project_record("p-ok", "Ok", &repo, false),
            project_record("p-arch", "Archived", &repo, true),
        ];
        let (local_env, _) = MockEnv::local(projects.clone());
        let remote_env = MockEnv::remote("vps");
        let (sock, server, handle) = start_hub(
            dir.path(),
            vec![Box::new(local_env), Box::new(remote_env)],
            adapter,
        );
        let mut client = UnixSocketHubClient::connect(&sock).unwrap();

        let remote_resp = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "vps".into(),
                op: LocalCliOperation::Desktop {
                    project_id: None,
                    operation: Box::new(DesktopOperation::Status),
                },
            })
            .unwrap();
        assert!(matches!(remote_resp, HubResponse::Error(_)));

        for bad_pid in ["missing", "p-arch"] {
            let resp = client
                .request(HubRequest::SubmitLocalCliJob {
                    env_id: "local".into(),
                    op: LocalCliOperation::Desktop {
                        project_id: Some(bad_pid.into()),
                        operation: Box::new(DesktopOperation::Status),
                    },
                })
                .unwrap();
            assert!(matches!(resp, HubResponse::Error(_)));
        }
        assert!(!cwd_log.exists());

        let HubResponse::LocalCliJobSubmitted { job_id } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Desktop {
                    project_id: Some("p-ok".into()),
                    operation: Box::new(DesktopOperation::Status),
                },
            })
            .unwrap()
        else {
            panic!("expected desktop job submitted");
        };
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin { lines },
        } = wait_client_job(&mut client, "local", job_id, Duration::from_secs(3))
        else {
            panic!("expected desktop status admin result");
        };
        let recorded = PathBuf::from(fs::read_to_string(&cwd_log).unwrap().trim());
        assert_eq!(recorded, fs::canonicalize(&repo).unwrap());
        assert!(!lines.join("\n").contains("sk-should-not-leak"));

        Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "init", "-b", "main"])
            .status()
            .unwrap();
        let git_lines = run_trusted_local_git_query(
            "local",
            EnvironmentKind::Local,
            &DesktopGitQuery::Status {
                project_id: "p-ok".into(),
            },
            &projects,
            &DesktopGitConfig::default(),
        )
        .unwrap();
        assert!(git_lines.iter().any(|l| l.contains("git status [p-ok]")));
        assert!(
            run_trusted_local_git_query(
                "vps",
                EnvironmentKind::Remote,
                &DesktopGitQuery::Status {
                    project_id: "p-ok".into(),
                },
                &projects,
                &DesktopGitConfig::default(),
            )
            .is_err()
        );

        // Hub `LocalCliOperation::Git` resolves trusted cwd strictly from registered local projects.
        let HubResponse::LocalCliJobSubmitted { job_id: git_job } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Git(Box::new(DesktopGitQuery::Status {
                    project_id: "p-ok".into(),
                })),
            })
            .unwrap()
        else {
            panic!("expected git job submitted");
        };
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Admin {
                lines: hub_git_lines,
            },
        } = wait_client_job(&mut client, "local", git_job, Duration::from_secs(3))
        else {
            panic!("expected git status Admin lines from Hub worker");
        };
        assert!(
            hub_git_lines
                .iter()
                .any(|l| l.contains("git status [p-ok]"))
        );

        for bad_pid in ["missing", "p-arch", repo.to_str().unwrap()] {
            let resp = client
                .request(HubRequest::SubmitLocalCliJob {
                    env_id: "local".into(),
                    op: LocalCliOperation::Git(Box::new(DesktopGitQuery::Status {
                        project_id: bad_pid.into(),
                    })),
                })
                .unwrap();
            assert!(matches!(resp, HubResponse::Error(_)));
        }
        let remote_git = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "vps".into(),
                op: LocalCliOperation::Git(Box::new(DesktopGitQuery::Status {
                    project_id: "p-ok".into(),
                })),
            })
            .unwrap();
        assert!(matches!(remote_git, HubResponse::Error(_)));

        server.shutdown();
        let _ = handle.join();
    }
}
