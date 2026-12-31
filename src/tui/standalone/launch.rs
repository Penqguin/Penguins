use super::*;

/// Runs a single alt-screen [`ThreadPane`] directly against `env` without Hub or tmux (`--no-tmux`).
///
/// Plain launch always opens a fresh New chat; only explicit `resume == true` restores the
/// previous workspace view (`docs/plan/chat-navigation.md`).
pub fn run_standalone(
    env: Box<dyn Environment>,
    config: Config,
    project_root: Option<String>,
    resume: bool,
) -> Result<(), String> {
    let env_id = env.id().to_owned();
    let mut client = StandaloneHubClient::new(env);
    let projects = match client.request(HubRequest::ListProjects {
        env_id: env_id.clone(),
    }) {
        Ok(HubResponse::Projects(p)) => p,
        _ => Vec::new(),
    };

    let registered: Vec<RegisteredProject> = projects
        .iter()
        .map(|p| RegisteredProject {
            id: p.id.clone(),
            root: PathBuf::from(&p.workspace_root),
        })
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let target = resolve_launch_target(&cwd, project_root.as_deref(), resume, &registered);
    let saved_state = WorkspaceState::load_default();
    let scope = WorkspaceState::standalone_scope_key();
    let saved_view = resume
        .then(|| saved_state.last_workspace_for_scope(scope))
        .flatten()
        .filter(|last| last.env_id.is_empty() || last.env_id == env_id);
    let chosen_project = if let Some(last) = saved_view
        && let Some(pid) = &last.project_id
    {
        projects
            .iter()
            .find(|p| p.id == *pid)
            .or_else(|| projects.first())
    } else {
        match target {
            LaunchTarget::Project(pid) => projects.iter().find(|p| p.id == pid),
            LaunchTarget::Resume => projects.first(),
        }
    };

    let project_id = chosen_project.map(|p| p.id.clone());
    // Validate saved thread_id against live threads so stale/deleted targets fall back cleanly.
    let thread_id = if let Some(last) = saved_view {
        last.thread_id
            .as_deref()
            .filter(|tid| {
                projects.iter().any(|p| {
                    p.threads
                        .iter()
                        .any(|t| t.meta.thread_id == *tid && t.meta.is_top_level())
                })
            })
            .map(str::to_owned)
    } else {
        None
    };

    let mut pane = ThreadPane::new("standalone".into(), env_id, thread_id, project_id, &config);
    pane.standalone_mode = true;
    pane.workspace_scope = Some(scope.to_owned());
    pane.review.change_watch_enabled = true;
    if let Some(proj) = chosen_project {
        pane.project_root = proj.workspace_root.clone();
    } else if let Some(root) = project_root {
        pane.project_root = root;
    }

    if let Err(err) = pane.sync_initial(&mut client) {
        pane.set_toast(err);
    }

    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("terminal init failed: {e}"))?;
    run_pane_with_session(&mut session, &mut pane, &mut client)
}
