#[cfg(unix)]
mod unix_tests {
    use penguins::env::capabilities::CapabilitySource;
    use penguins::env::local_cli::{
        LocalCliAdapter, LocalCliConfig, LocalCliError, LocalCliJobStatus, LocalCliOperation,
        LocalCliResult, UsageKind, UsageQuery,
    };
    use penguins::env::{Environment, EnvironmentError};
    use penguins::protocol::{EnvironmentKind, HubClient, HubRequest, HubResponse};
    use penguins::tui::standalone::StandaloneHubClient;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "penguins-cli-test-{label}-{}-{id}",
                std::process::id()
            ));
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

    fn write_fake_t3(dir: &Path, script_body: &str) -> PathBuf {
        let path = dir.join("t3");
        let content = format!("#!/bin/sh\n{script_body}\n");
        fs::write(&path, content).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn wait_for_job(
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
                status @ (LocalCliJobStatus::Completed { .. }
                | LocalCliJobStatus::Failed { .. }) => {
                    return status;
                }
                LocalCliJobStatus::Pending | LocalCliJobStatus::Running => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for job {job_id}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn remote_and_non_local_env_ids_never_spawn_subprocess() {
        let dir = TempDir::new("remote-gate");
        let marker = dir.path().join("invoked");
        let fake = write_fake_t3(
            dir.path(),
            &format!("echo spawned >> '{}'\necho ok", marker.display()),
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });

        let err = adapter
            .submit(
                "vps",
                EnvironmentKind::Remote,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap_err();
        assert!(matches!(err, LocalCliError::Unsupported { .. }));
        assert!(matches!(
            err.to_environment_error(),
            EnvironmentError::Unsupported(_)
        ));

        let err = adapter
            .submit(
                "local",
                EnvironmentKind::Remote,
                LocalCliOperation::Usage(UsageQuery::limits()),
            )
            .unwrap_err();
        assert!(matches!(err, LocalCliError::Unsupported { .. }));

        let err = adapter
            .submit(
                "secondary-local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap_err();
        assert!(matches!(err, LocalCliError::Unsupported { .. }));

        std::thread::sleep(Duration::from_millis(50));
        assert!(!marker.exists(), "remote request must never spawn fake t3");
    }

    #[test]
    fn probe_capabilities_detects_cli_server_mismatch_and_usage_subcommands() {
        let dir = TempDir::new("probe");
        let base_dir = dir.path().join("home");
        fs::create_dir_all(&base_dir).unwrap();
        let fake = write_fake_t3(
            dir.path(),
            r#"
case "$1" in
  --version)
    echo "t3 v0.1.18-nightly.20261222.6640"
    ;;
  status)
    echo '{"service":{"supported":true,"installed":true,"installedVersion":"0.1.16","otherBaseDir":null},"connect":{"enabled":false},"lan":{"enabled":true}}'
    ;;
  usage)
    if [ "$2" = "--help" ]; then
      echo "SUBCOMMANDS"
      echo "  limits  Read cached subscription limits."
      echo "  tokens  Read token totals."
      echo "  cost    Read estimated cost."
    fi
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            base_dir: Some(base_dir),
            ..LocalCliConfig::default()
        });

        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeCapabilities,
            )
            .unwrap();
        let LocalCliJobStatus::Completed {
            result: LocalCliResult::Capabilities(caps),
        } = wait_for_job(&adapter, job, Duration::from_secs(5))
        else {
            panic!("expected completed capabilities probe");
        };

        assert_eq!(
            caps.cli_version.as_deref(),
            Some("0.1.18-nightly.20261222.6640")
        );
        assert_eq!(caps.server_version.as_deref(), Some("0.1.16"));
        assert!(caps.version_mismatch);
        assert_eq!(caps.usage.limits, CapabilitySource::LocalCli);
        assert_eq!(caps.usage.tokens, CapabilitySource::LocalCli);
        assert_eq!(caps.usage.cost, CapabilitySource::LocalCli);
        assert!(
            adapter
                .cached_capabilities("local", EnvironmentKind::Local)
                .version_mismatch
        );
    }

    #[test]
    fn enforces_argv_safety_base_dir_and_never_passes_json_for_usage() {
        let dir = TempDir::new("argv");
        let args_log = dir.path().join("args.log");
        let base_dir = dir.path().join("my base dir");
        fs::create_dir_all(&base_dir).unwrap();
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"
for arg in "$@"; do
  printf '%s\n' "$arg" >> '{}'
done
echo '{{"readAt":"2026-12-22T00:00:00Z","cached":true,"accounts":[],"notices":[]}}'
"#,
                args_log.display()
            ),
        );
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            base_dir: Some(base_dir.clone()),
            ..LocalCliConfig::default()
        });

        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Usage(UsageQuery::limits()),
            )
            .unwrap();
        match wait_for_job(&adapter, job, Duration::from_secs(5)) {
            LocalCliJobStatus::Completed {
                result: LocalCliResult::Usage(_),
            } => {}
            other => panic!("expected completed usage limits result, got {other:?}"),
        }

        let recorded: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            !recorded.iter().any(|a| a == "--json"),
            "usage subcommands emit JSON by default and must NOT pass --json: {recorded:?}"
        );
        assert_eq!(
            recorded,
            vec![
                "usage".to_owned(),
                "limits".to_owned(),
                "--base-dir".to_owned(),
                base_dir.display().to_string(),
            ]
        );
    }

    #[test]
    fn timeout_kills_slow_process_and_returns_unconfirmed() {
        let dir = TempDir::new("timeout");
        let fake = write_fake_t3(dir.path(), "sleep 5\necho late");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            timeout: Duration::from_millis(120),
            ..LocalCliConfig::default()
        });

        let start = Instant::now();
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        let status = wait_for_job(&adapter, job, Duration::from_secs(3));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout kill should return promptly"
        );
        assert!(matches!(
            status,
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed { .. }
            }
        ));
    }

    #[test]
    fn stdout_over_limit_fails_with_output_too_large() {
        let dir = TempDir::new("cap");
        let fake = write_fake_t3(dir.path(), "head -c 4096 /dev/zero | tr '\\0' 'a'");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            max_output_bytes: 512,
            ..LocalCliConfig::default()
        });

        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        assert!(matches!(
            wait_for_job(&adapter, job, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::OutputTooLarge { limit_bytes: 512 }
            }
        ));
    }

    #[test]
    fn queue_limit_rejects_excess_jobs_with_busy() {
        let dir = TempDir::new("busy");
        let fake = write_fake_t3(dir.path(), "sleep 0.2\necho 't3 v0.1.16'");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            max_concurrent_jobs: 1,
            max_pending_jobs: 1,
            ..LocalCliConfig::default()
        });

        let j1 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !matches!(
            adapter.poll("local", EnvironmentKind::Local, j1),
            Ok(LocalCliJobStatus::Running)
        ) {
            assert!(Instant::now() < deadline, "job 1 never started running");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _j2 = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        let j3 = adapter.submit(
            "local",
            EnvironmentKind::Local,
            LocalCliOperation::ProbeVersion,
        );
        assert!(matches!(j3, Err(LocalCliError::Busy { .. })));
    }

    #[test]
    fn missing_binary_returns_unsupported() {
        let dir = TempDir::new("missing");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(dir.path().join("does-not-exist-t3")),
            ..LocalCliConfig::default()
        });
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::ProbeVersion,
            )
            .unwrap();
        assert!(matches!(
            wait_for_job(&adapter, job, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unsupported { .. }
            }
        ));
    }

    #[test]
    fn unknown_subcommand_exit_degrades_cached_usage_capability() {
        let dir = TempDir::new("degrade");
        let fake = write_fake_t3(dir.path(), "echo 'unknown subcommand: cost' >&2\nexit 2");
        let adapter = LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        });
        let job = adapter
            .submit(
                "local",
                EnvironmentKind::Local,
                LocalCliOperation::Usage(UsageQuery::cost(None, None)),
            )
            .unwrap();
        assert!(matches!(
            wait_for_job(&adapter, job, Duration::from_secs(3)),
            LocalCliJobStatus::Failed {
                error: LocalCliError::Unsupported { .. }
            }
        ));
        let caps = adapter.cached_capabilities("local", EnvironmentKind::Local);
        assert!(!caps.usage.cost.is_available());
    }

    struct StubEnv {
        id: String,
        kind: EnvironmentKind,
    }

    impl Environment for StubEnv {
        fn id(&self) -> &str {
            &self.id
        }
        fn summary(&self) -> penguins::protocol::EnvironmentSummary {
            penguins::protocol::EnvironmentSummary {
                id: self.id.clone(),
                label: self.id.clone(),
                kind: self.kind,
                connected: true,
                ssh_host: None,
            }
        }
        fn fetch_shell(&mut self) -> Result<penguins::env::ShellSnapshot, EnvironmentError> {
            Ok(penguins::env::ShellSnapshot::default())
        }
        fn fetch_thread(
            &mut self,
            _: &str,
        ) -> Result<penguins::protocol::ThreadSnapshotData, EnvironmentError> {
            Err(EnvironmentError::Unsupported("stub".into()))
        }
        fn pending_requests_snapshot(
            &mut self,
            _: &str,
        ) -> Result<penguins::requests::RequestSnapshot, EnvironmentError> {
            Err(EnvironmentError::Unsupported("stub".into()))
        }
        fn list_models(
            &mut self,
        ) -> Result<Vec<penguins::protocol::ModelCatalogEntry>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_skills(
            &mut self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_branches(
            &mut self,
            _: &str,
        ) -> Result<Vec<penguins::protocol::BranchInfo>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn add_project(
            &mut self,
            _: &str,
        ) -> Result<penguins::env::ProjectRecord, EnvironmentError> {
            Err(EnvironmentError::Unsupported("stub".into()))
        }
        fn create_thread(
            &mut self,
            _: &penguins::protocol::CreateThreadSpec,
        ) -> Result<String, EnvironmentError> {
            Err(EnvironmentError::Unsupported("stub".into()))
        }
        fn send_message(
            &mut self,
            _: &str,
            _: &str,
        ) -> Result<penguins::env::SendResult, EnvironmentError> {
            Err(EnvironmentError::Unsupported("stub".into()))
        }
        fn interrupt_turn(&mut self, _: &str, _: &str, _: bool) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn respond_request(
            &mut self,
            _: &str,
            _: &str,
            _: penguins::protocol::RequestResponse,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_model(
            &mut self,
            _: &str,
            _: &penguins::protocol::ModelSelection,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_runtime_mode(
            &mut self,
            _: &str,
            _: penguins::protocol::RuntimeMode,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_interaction_mode(
            &mut self,
            _: &str,
            _: penguins::protocol::InteractionMode,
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
        fn poll_events(
            &mut self,
            _: Duration,
        ) -> Result<Vec<penguins::env::EnvEvent>, EnvironmentError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn standalone_shares_local_cli_adapter_and_rejects_remote() {
        let dir = TempDir::new("standalone");
        let fake = write_fake_t3(
            dir.path(),
            r#"echo '{"readAt":"2026-12-22T00:00:00Z","cached":true,"accounts":[],"notices":[]}'"#,
        );
        let adapter = Arc::new(LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        }));

        let mut local = StandaloneHubClient::new(Box::new(StubEnv {
            id: "local".into(),
            kind: EnvironmentKind::Local,
        }))
        .with_local_cli(adapter.clone());

        let HubResponse::LocalCliJobSubmitted { job_id } = local
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Usage(UsageQuery::new(UsageKind::Limits, None, None)),
            })
            .unwrap()
        else {
            panic!("expected job submitted");
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_event = false;
        while Instant::now() < deadline {
            if let Some(penguins::protocol::HubEvent::LocalCliJobUpdated(update)) =
                local.poll_event(Duration::from_millis(20)).unwrap()
                && update.job_id == job_id
                && matches!(
                    update.status,
                    LocalCliJobStatus::Completed {
                        result: LocalCliResult::Usage(_)
                    }
                )
            {
                saw_event = true;
                break;
            }
        }
        assert!(saw_event, "expected LocalCliJobUpdated event in standalone");

        let mut remote = StandaloneHubClient::new(Box::new(StubEnv {
            id: "vps".into(),
            kind: EnvironmentKind::Remote,
        }))
        .with_local_cli(adapter);
        let resp = remote
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "vps".into(),
                op: LocalCliOperation::Usage(UsageQuery::limits()),
            })
            .unwrap();
        assert!(matches!(resp, HubResponse::Error(_)));
    }

    #[test]
    fn hub_server_owns_local_cli_adapter_and_routes_updates_to_submitter() {
        use penguins::hub::client::UnixSocketHubClient;
        use penguins::hub::server::HubServer;

        let dir = TempDir::new("hub-cli");
        let marker = dir.path().join("invoked");
        let fake = write_fake_t3(
            dir.path(),
            &format!(
                r#"
echo spawned >> '{}'
echo '{{"readAt":"2026-12-22T00:00:00Z","cached":true,"accounts":[],"notices":[]}}'
"#,
                marker.display()
            ),
        );
        let adapter = Arc::new(LocalCliAdapter::new(LocalCliConfig {
            binary_override: Some(fake),
            ..LocalCliConfig::default()
        }));
        let sock = dir.path().join("hub.sock");
        let server = Arc::new(
            HubServer::new(
                &sock,
                vec![
                    Box::new(StubEnv {
                        id: "local".into(),
                        kind: EnvironmentKind::Local,
                    }),
                    Box::new(StubEnv {
                        id: "vps".into(),
                        kind: EnvironmentKind::Remote,
                    }),
                ],
            )
            .with_state_path(None)
            .with_local_cli(adapter),
        );
        let server_thread = {
            let s = server.clone();
            std::thread::spawn(move || s.run())
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut client = loop {
            match UnixSocketHubClient::connect(&sock) {
                Ok(c) => break c,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("hub failed to start: {e}"),
            }
        };
        let mut other_client = UnixSocketHubClient::connect(&sock).unwrap();

        assert!(matches!(
            client.request(HubRequest::SubscribeSidebar).unwrap(),
            HubResponse::Sidebar(_)
        ));
        assert!(matches!(
            other_client.request(HubRequest::SubscribeSidebar).unwrap(),
            HubResponse::Sidebar(_)
        ));

        // Remote request must fail immediately with zero subprocess spawns.
        let remote_resp = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "vps".into(),
                op: LocalCliOperation::Usage(UsageQuery::limits()),
            })
            .unwrap();
        assert!(matches!(remote_resp, HubResponse::Error(_)));
        std::thread::sleep(Duration::from_millis(40));
        assert!(!marker.exists(), "hub remote request must never spawn t3");

        // Local request returns immediately and pushes completion only to submitter.
        let HubResponse::LocalCliJobSubmitted { job_id } = client
            .request(HubRequest::SubmitLocalCliJob {
                env_id: "local".into(),
                op: LocalCliOperation::Usage(UsageQuery::limits()),
            })
            .unwrap()
        else {
            panic!("expected HubResponse::LocalCliJobSubmitted");
        };

        let event_deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_push = false;
        while Instant::now() < event_deadline {
            if let Some(penguins::protocol::HubEvent::LocalCliJobUpdated(update)) =
                client.poll_event(Duration::from_millis(25)).unwrap()
                && update.job_id == job_id
                && matches!(
                    update.status,
                    LocalCliJobStatus::Completed {
                        result: LocalCliResult::Usage(_)
                    }
                )
            {
                saw_push = true;
                break;
            }
        }
        assert!(
            saw_push,
            "expected Hub to push LocalCliJobUpdated to submitter"
        );
        assert!(matches!(
            client
                .request(HubRequest::PollLocalCliJob {
                    env_id: "local".into(),
                    job_id,
                })
                .unwrap(),
            HubResponse::LocalCliJob(LocalCliJobStatus::Completed {
                result: LocalCliResult::Usage(_)
            })
        ));
        assert!(
            !matches!(
                other_client.poll_event(Duration::from_millis(50)).unwrap(),
                Some(penguins::protocol::HubEvent::LocalCliJobUpdated(_))
            ),
            "non-submitting client must not receive another client's CLI job update"
        );

        server.shutdown();
        let _ = server_thread.join().unwrap();
    }
}
