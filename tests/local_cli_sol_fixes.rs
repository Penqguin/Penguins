#[cfg(unix)]
mod unix_tests {
    use penguins::env::capabilities::CapabilitySource;
    use penguins::env::local_cli::desktop::{DesktopOperation, ThemeTarget};
    use penguins::env::local_cli::integration::{MAX_ADMIN_LINES, bound_admin_lines};
    use penguins::env::local_cli::projects::{
        ProjectIdentity, ProjectOperation, ProjectRenameRequest,
    };
    use penguins::env::local_cli::workflows::{
        WorkflowOperation, WorkflowShowQuery, WorkflowSignalRequest,
    };
    use penguins::env::local_cli::{
        LocalCliAdapter, LocalCliConfig, LocalCliError, LocalCliJobStatus, LocalCliOperation,
        LocalCliResult, UsageQuery,
    };
    use penguins::env::{
        EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    };
    use penguins::hub::client::UnixSocketHubClient;
    use penguins::hub::server::HubServer;
    use penguins::protocol::{
        BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent,
        HubRequest, HubResponse, InteractionMode, ModelCatalogEntry, ModelSelection,
        RequestResponse, RuntimeMode, ThreadSnapshotData,
    };
    use penguins::requests::RequestSnapshot;
    use penguins::skills::Skill;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "penguins-lcli-sol-{label}-{}-{id}",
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

    struct LocalStubEnv;

    impl Environment for LocalStubEnv {
        fn id(&self) -> &str {
            "local"
        }
        fn summary(&self) -> EnvironmentSummary {
            EnvironmentSummary {
                id: "local".into(),
                label: "local".into(),
                kind: EnvironmentKind::Local,
                connected: true,
                ssh_host: None,
            }
        }
        fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
            Ok(ShellSnapshot::default())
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
            Ok(Vec::new())
        }
    }

    fn start_hub(
        dir: &Path,
        adapter: Arc<LocalCliAdapter>,
    ) -> (PathBuf, Arc<HubServer>, thread::JoinHandle<()>) {
        let sock = dir.join("hub.sock");
        let server = Arc::new(
            HubServer::new(&sock, vec![Box::new(LocalStubEnv)])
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

    #[test]
    fn sol_signal_termination_is_unconfirmed_for_writes_and_rejected_for_reads() {
        let dir = TempDir::new("signal");
        let fake = write_fake_t3(
            dir.path(),
            r#"
case "$1:$2" in
  workflow:show)
    if [ "$3" = "r-sig" ]; then
      echo '{"run":{"runId":"r-sig","workflow":"wf","version":1,"status":"waiting","pauses":0,"retired":false,"startedAt":"2026-12-22T00:00:00Z","updatedAt":"2026-12-22T00:00:00Z"},"steps":[]}'
      exit 0
    fi
    kill -TERM $$
    ;;
  workflow:questions)
    echo '[{"runId":"r-sig","name":"w1","request":{"title":"Ok?","choices":["yes"]},"askedAt":"2026-12-22T00:00:01Z"}]'
    ;;
  workflow:signal|theme:set|project:rename)
    kill -KILL $$
    ;;
  --version:*)
    kill -TERM $$
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });

        let j_ro = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j_ro, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Rejected {
                    exit_code: None,
                    ..
                }
            }
        ));
        let j_wf_ro = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Workflow(Box::new(WorkflowOperation::Show(
                    WorkflowShowQuery::new("r-read"),
                ))),
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j_wf_ro, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Rejected {
                    exit_code: None,
                    ..
                }
            }
        ));

        let j_wf_w = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Workflow(Box::new(WorkflowOperation::Signal(
                    WorkflowSignalRequest {
                        run_id: "r-sig".into(),
                        wait: "w1".into(),
                        asked_at: "2026-12-22T00:00:01Z".into(),
                        choice: "yes".into(),
                        signal_id: "sig-kill".into(),
                    },
                ))),
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j_wf_w, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));

        let j_desk_w = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Desktop {
                    project_id: None,
                    operation: Box::new(DesktopOperation::ThemeSet {
                        target: ThemeTarget::Id { id: "dark".into() },
                        confirmed: true,
                    }),
                },
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j_desk_w, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));

        let target = ProjectIdentity {
            env_id: "local".into(),
            project_id: "p1".into(),
            title: "A".into(),
            workspace_root: dir.path().display().to_string(),
            archived: false,
        };
        let snap = ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p1".into(),
                title: "A".into(),
                workspace_root: dir.path().display().to_string(),
                archived: false,
            }],
            threads: Vec::new(),
            workflows: Vec::new(),
        };
        let j_proj_w = adapter
            .submit_project_with_shell(
                "local",
                EnvironmentKind::Local,
                ProjectOperation::Rename(
                    ProjectRenameRequest::new(target, "B").with_confirmed(true),
                ),
                Arc::new(move || Ok(snap.clone())),
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j_proj_w, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));
    }

    #[test]
    fn sol_descendant_holding_pipes_open_after_parent_exit_hits_deadline() {
        let dir = TempDir::new("pipe-hold");
        let fake = write_fake_t3(
            dir.path(),
            r#"
(sleep 30) &
exit 0
"#,
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            timeout: Duration::from_millis(180),
            ..LocalCliConfig::default()
        });
        let started = Instant::now();
        let job_id = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        let status = wait_adapter_job(&adapter, job_id, Duration::from_secs(3));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must not block on held pipe"
        );
        assert!(matches!(
            status,
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));
    }

    #[test]
    fn sol_client_ownership_enforced_after_delivery_and_bounded() {
        let dir = TempDir::new("owner");
        let fake = write_fake_t3(
            dir.path(),
            r#"
if [ "$1" = "--version" ]; then
  echo "t3 v0.1.18"
else
  exit 1
fi
"#,
        );
        let adapter = Arc::new(LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        }));
        let (sock, server, handle) = start_hub(dir.path(), adapter);

        let mut client_a = UnixSocketHubClient::connect(&sock).unwrap();
        let mut client_b = UnixSocketHubClient::connect(&sock).unwrap();
        assert!(matches!(
            client_a.request(HubRequest::SubscribeSidebar).unwrap(),
            HubResponse::Sidebar(_)
        ));
        assert!(matches!(
            client_b.request(HubRequest::SubscribeSidebar).unwrap(),
            HubResponse::Sidebar(_)
        ));
        let HubResponse::LocalCliJobSubmitted { job_id } = client_a
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::ProbeVersion,
            })
            .unwrap()
        else {
            panic!("expected job submitted");
        };

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match client_a.poll_event(Duration::from_millis(50)).unwrap() {
                Some(HubEvent::LocalCliJobUpdated(upd)) if upd.job_id == job_id => break,
                _ => assert!(
                    Instant::now() < deadline,
                    "client A never got delivery event"
                ),
            }
        }

        // Client B MUST be denied even AFTER delivery.
        let b_resp = client_b
            .request(HubRequest::PollLocalCliJob {
                env_id: "local".into(),
                job_id,
            })
            .unwrap();
        assert!(matches!(b_resp, HubResponse::Error(_)));

        // Client A can still poll its own delivered job while retained.
        let a_resp = client_a
            .request(HubRequest::PollLocalCliJob {
                env_id: "local".into(),
                job_id,
            })
            .unwrap();
        assert!(matches!(
            a_resp,
            HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
                result: LocalCliResult::Version(_)
            })
        ));

        // Submit >64 more jobs so bounded eviction drops the earliest job cleanly.
        for _ in 0..70 {
            let HubResponse::LocalCliJobSubmitted { job_id: j } = client_a
                .request(HubRequest::SubmitLocalCliJob {
                    env_id: "local".into(),
                    op: LocalCliOperation::ProbeVersion,
                })
                .unwrap()
            else {
                panic!("expected job submitted");
            };
            let _ = wait_client_job(&mut client_a, "local", j, Duration::from_secs(3));
        }
        let evicted = client_a
            .request(HubRequest::PollLocalCliJob {
                env_id: "local".into(),
                job_id,
            })
            .unwrap();
        assert!(matches!(evicted, HubResponse::Error(_)));

        server.shutdown();
        let _ = handle.join();
    }

    #[test]
    fn sol_capability_merge_preserves_runtime_rejection_and_tracks_key_changes() {
        let dir = TempDir::new("cap-merge");
        let base_dir = dir.path().join("home");
        fs::create_dir_all(&base_dir).unwrap();
        let fake = write_fake_t3(
            dir.path(),
            r#"
case "$1:$2" in
  --version:*)
    echo "t3 v0.1.18"
    ;;
  status:*)
    echo '{"service":{"supported":true,"installed":true,"installedVersion":"0.1.18"},"connect":{"enabled":false},"lan":{"enabled":false}}'
    ;;
  usage:--help)
    echo "  limits  Cached limits"
    echo "  tokens  Token totals"
    echo "  cost    Cost estimate"
    ;;
  usage:cost)
    echo "unknown subcommand: cost" >&2
    exit 2
    ;;
  *)
    exit 0
    ;;
esac
"#,
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake.clone()),
            base_dir: Some(base_dir),
            ..LocalCliConfig::default()
        });

        let j1 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(c1),
        } = wait_adapter_job(&adapter, j1, Duration::from_secs(3))
        else {
            panic!("expected probe caps");
        };
        assert_eq!(c1.usage.cost, CapabilitySource::LocalCli);

        let j2 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Usage(UsageQuery::cost(None, None)),
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, j2, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unsupported { .. }
            }
        ));

        let j3 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(c3),
        } = wait_adapter_job(&adapter, j3, Duration::from_secs(3))
        else {
            panic!("expected re-probed caps");
        };
        assert!(matches!(
            c3.usage.cost,
            CapabilitySource::Unsupported { .. }
        ));
        assert_eq!(c3.usage.limits, CapabilitySource::LocalCli);

        adapter.record_server_version("local", Some("0.1.19".into()));
        let after_ver = adapter.cached_capabilities("local", EnvironmentKind::Local);
        assert_eq!(after_ver.server_version.as_deref(), Some("0.1.19"));
        assert_eq!(after_ver.usage.cost, CapabilitySource::Unknown);

        adapter.invalidate_capabilities("local");
        let j4 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(c4),
        } = wait_adapter_job(&adapter, j4, Duration::from_secs(3))
        else {
            panic!("expected fresh probe caps");
        };
        assert_eq!(c4.usage.cost, CapabilitySource::LocalCli);

        let replacement = dir.path().join("t3.new");
        fs::write(&replacement, "#!/bin/sh\necho 't3 v0.1.20'\n").unwrap();
        let mut perms = fs::metadata(&replacement).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&replacement, perms).unwrap();
        fs::rename(&replacement, &fake).unwrap();
        let after_bin = adapter.cached_capabilities("local", EnvironmentKind::Local);
        assert_eq!(after_bin.usage.limits, CapabilitySource::Unknown);

        let long_lines: Vec<String> = (0..(MAX_ADMIN_LINES + 10))
            .map(|i| format!("\x1b[31mline-{i}\x1b[0m"))
            .collect();
        let bounded = bound_admin_lines(long_lines);
        assert_eq!(bounded.len(), MAX_ADMIN_LINES + 1);
        assert_eq!(bounded[0], "line-0");
        assert!(bounded.last().unwrap().contains("truncated"));
    }
    #[test]
    fn fresh_status_replaces_cached_version_and_invalidation_clears_it() {
        let dir = TempDir::new("fresh-version");
        let version = dir.path().join("version");
        fs::write(&version, "2.0.0").unwrap();
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"
case "$1" in
  --version) echo 't3 v1.0.0' ;;
  status) v=$(cat '{}'); echo "{{\"service\":{{\"installedVersion\":\"$v\"}}}}" ;;
  *) exit 0 ;;
esac
"#,
                version.display()
            ),
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });
        adapter.record_server_version("local", Some("1.0.0".into()));
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(caps),
        } = wait_adapter_job(&adapter, job, Duration::from_secs(3))
        else {
            panic!("probe failed")
        };
        assert_eq!(caps.server_version.as_deref(), Some("2.0.0"));
        assert_eq!(
            adapter
                .cached_capabilities("local", EnvironmentKind::Local)
                .server_version
                .as_deref(),
            Some("2.0.0")
        );
        adapter.invalidate_capabilities("local");
        assert_eq!(
            adapter
                .cached_capabilities("local", EnvironmentKind::Local)
                .server_version,
            None
        );
    }

    #[test]
    fn reservations_serialize_project_writes_until_reconciled() {
        let dir = TempDir::new("reservation");
        let fake = write_fake_t3(dir.path(), "exit 0");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });
        let target = ProjectIdentity {
            env_id: "local".into(),
            project_id: "p1".into(),
            title: "A".into(),
            workspace_root: dir.path().display().to_string(),
            archived: false,
        };
        let reservation = adapter
            .reserve_project_dispatch("local", EnvironmentKind::Local, "p1")
            .unwrap();
        assert!(matches!(
            adapter.reserve_project_dispatch("local", EnvironmentKind::Local, "p2"),
            Err(LocalCliError::Busy { .. })
        ));
        let job = reservation
            .dispatch(ProjectOperation::Rename(
                ProjectRenameRequest::new(target, "B").with_confirmed(true),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let pending = loop {
            if let Some(pending) = adapter.take_pending_project_reconcile(job) {
                break pending;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(
            adapter.reserve_project_dispatch("local", EnvironmentKind::Local, "p2"),
            Err(LocalCliError::Busy { .. })
        ));
        adapter.finish_reconciled_job(
            job,
            pending.env_id,
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed {
                    reason: "test".into(),
                },
            },
        );
        assert!(
            adapter
                .reserve_project_dispatch("local", EnvironmentKind::Local, "p2")
                .is_ok()
        );
    }

    #[test]
    fn undelivered_results_count_toward_outstanding_limit() {
        let dir = TempDir::new("outstanding");
        let fake = write_fake_t3(dir.path(), "echo 't3 v1.0.0'");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            max_concurrent_jobs: 1,
            max_pending_jobs: 1,
            ..LocalCliConfig::default()
        });
        for _ in 0..2 {
            let job = adapter
                .submit(
                    "local",
                    EnvironmentKind::Local,
                    LocalCliOperation::ProbeVersion,
                )
                .unwrap();
            wait_adapter_job(&adapter, job, Duration::from_secs(3));
        }
        assert!(matches!(
            adapter.submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion
            ),
            Err(LocalCliError::Busy { .. })
        ));
        assert_eq!(adapter.drain_completed().len(), 2);
        assert!(
            adapter
                .submit(
                    "local",
                    EnvironmentKind::Local,
                    LocalCliOperation::ProbeVersion
                )
                .is_ok()
        );
    }
    #[test]
    fn escaped_descendant_cannot_extend_pipe_deadline() {
        let dir = TempDir::new("escaped-pipe");
        let fake = write_fake_t3(
            dir.path(),
            r#"
python3 -c 'import os,time; pid=os.fork(); (os.setsid(),time.sleep(1)) if pid == 0 else None'
exit 0
"#,
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            timeout: Duration::from_millis(180),
            ..LocalCliConfig::default()
        });
        let started = Instant::now();
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, job, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));
        assert!(started.elapsed() < Duration::from_millis(850));
    }
    #[test]
    fn invalidated_inflight_probe_is_rejected() {
        let dir = TempDir::new("invalidated-probe");
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                "if [ \"$1\" = --version ]; then touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; echo 1.0.0; elif [ \"$1\" = status ]; then echo '{{}}'; else echo help; fi",
                started.display(),
                release.display()
            ),
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            timeout: Duration::from_secs(5),
            ..Default::default()
        });
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !started.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists());
        adapter.invalidate_capabilities("local");
        fs::write(release, "").unwrap();
        assert!(matches!(
            wait_adapter_job(&adapter, job, Duration::from_secs(5)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Busy { .. }
            }
        ));
        assert_eq!(
            adapter
                .cached_capabilities("local", EnvironmentKind::Local)
                .usage
                .cost,
            CapabilitySource::Unknown
        );
    }
}
