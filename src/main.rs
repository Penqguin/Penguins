//! Penguins CLI entrypoint.
//!
//! Dispatches top-level user invocations (default tmux workspace, `--no-tmux`
//! standalone mode, `--project`, `--resume`, optional `-L <tmux-socket>`),
//! direct passthrough to the installed `t3` CLI (`penguins <subcommand> ...`
//! and `penguins t3 ...`), and internal pane/daemon subcommands (`__hub`,
//! `__sidebar`, `__thread`) spawned inside the `penguins` tmux session.

use penguins::config::Config;
use penguins::env::local::LocalEnvironment;
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::hub::{is_hub_running, socket_path};
use penguins::protocol::{
    HubClient, HubRequest, HubResponse, SidebarAction, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode,
};
use penguins::state::{LastWorkspaceView, WorkspaceState};
use penguins::t3_cli;
use penguins::terminal_text;
use penguins::tmux::layout::{LaunchTarget, RegisteredProject, TmuxLayout, resolve_launch_target};
use penguins::tmux::shell::posix_quote;
use penguins::tmux::{RealTmux, TmuxRunner};
use penguins::tui::{
    run_review_pane_loop, run_sidebar_loop, run_standalone, run_thread_pane_loop_scoped,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_SESSION: &str = "penguins";

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Version,
    Help,
    Launch {
        project: Option<String>,
        resume: bool,
        no_tmux: bool,
        tmux_socket: Option<String>,
        session: String,
    },
    Hub {
        socket: PathBuf,
        session: String,
        tmux_socket: Option<String>,
    },
    Sidebar {
        socket: PathBuf,
    },
    Thread {
        socket: PathBuf,
        pane_id: String,
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        scope: Option<String>,
    },
    Review {
        socket: PathBuf,
        pane_id: String,
        env_id: String,
        thread_id: Option<String>,
        scope: Option<String>,
        fallback_turn_id: Option<String>,
    },
}

fn parse_args(args: &[String]) -> Result<CliAction, String> {
    match args.first().map(String::as_str) {
        Some("-V" | "--version") => return Ok(CliAction::Version),
        Some("-h" | "--help") => return Ok(CliAction::Help),
        Some("__hub") => return parse_hub_args(&args[1..]),
        Some("__sidebar") => return parse_sidebar_args(&args[1..]),
        Some("__thread") => return parse_thread_args(&args[1..]),
        Some("__review") => return parse_review_args(&args[1..]),
        _ => {}
    }

    let mut project = None;
    let mut resume = false;
    let mut no_tmux = false;
    let mut tmux_socket = None;
    let mut session = DEFAULT_SESSION.to_owned();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--project" | "-p" => {
                let value = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing path after --project.".to_owned())?;
                project = Some(value.clone());
                idx += 2;
            }
            "--resume" => {
                resume = true;
                idx += 1;
            }
            "--no-tmux" => {
                no_tmux = true;
                idx += 1;
            }
            "-L" | "--tmux-socket" => {
                let value = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing tmux socket name after -L.".to_owned())?;
                tmux_socket = Some(value.clone());
                idx += 2;
            }
            "--session" => {
                let value = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing session name after --session.".to_owned())?;
                session = value.clone();
                idx += 2;
            }
            "-V" | "--version" => return Ok(CliAction::Version),
            "-h" | "--help" => return Ok(CliAction::Help),
            other => {
                return Err(format!(
                    "Unexpected argument `{other}`. Run `penguins --help` for usage, or `penguins t3 ...` to forward directly to the installed `t3` CLI."
                ));
            }
        }
    }
    Ok(CliAction::Launch {
        project,
        resume,
        no_tmux,
        tmux_socket,
        session,
    })
}

fn parse_hub_args(args: &[String]) -> Result<CliAction, String> {
    let mut socket = None;
    let mut session = DEFAULT_SESSION.to_owned();
    let mut tmux_socket = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --socket.".to_owned())?,
                ));
                idx += 2;
            }
            "--session" => {
                session = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing value after --session.".to_owned())?
                    .clone();
                idx += 2;
            }
            "-L" | "--tmux-socket" => {
                tmux_socket = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after -L.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            other => return Err(format!("Unknown __hub argument `{other}`.")),
        }
    }
    let socket = socket.ok_or_else(|| "__hub requires --socket <path>.".to_owned())?;
    Ok(CliAction::Hub {
        socket,
        session,
        tmux_socket,
    })
}

fn parse_sidebar_args(args: &[String]) -> Result<CliAction, String> {
    let mut socket = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --socket.".to_owned())?,
                ));
                idx += 2;
            }
            other => return Err(format!("Unknown __sidebar argument `{other}`.")),
        }
    }
    let socket = socket.ok_or_else(|| "__sidebar requires --socket <path>.".to_owned())?;
    Ok(CliAction::Sidebar { socket })
}

fn parse_thread_args(args: &[String]) -> Result<CliAction, String> {
    let mut socket = None;
    let mut pane_id = "browse".to_owned();
    let mut env_id = "local".to_owned();
    let mut thread_id = None;
    let mut project_id = None;
    let mut scope = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --socket.".to_owned())?,
                ));
                idx += 2;
            }
            "--pane-id" => {
                pane_id = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing value after --pane-id.".to_owned())?
                    .clone();
                idx += 2;
            }
            "--env" => {
                env_id = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing value after --env.".to_owned())?
                    .clone();
                idx += 2;
            }
            "--thread" => {
                thread_id = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --thread.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            "--project" => {
                project_id = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --project.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            "--scope" => {
                scope = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --scope.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            other => return Err(format!("Unknown __thread argument `{other}`.")),
        }
    }
    let socket = socket.ok_or_else(|| "__thread requires --socket <path>.".to_owned())?;
    Ok(CliAction::Thread {
        socket,
        pane_id,
        env_id,
        thread_id,
        project_id,
        scope,
    })
}

fn parse_review_args(args: &[String]) -> Result<CliAction, String> {
    let mut socket = None;
    let mut pane_id = "review".to_owned();
    let mut env_id = "local".to_owned();
    let mut thread_id = None;
    let mut scope = None;
    let mut fallback_turn_id = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --socket.".to_owned())?,
                ));
                idx += 2;
            }
            "--pane-id" => {
                pane_id = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing value after --pane-id.".to_owned())?
                    .clone();
                idx += 2;
            }
            "--env" => {
                env_id = args
                    .get(idx + 1)
                    .ok_or_else(|| "Missing value after --env.".to_owned())?
                    .clone();
                idx += 2;
            }
            "--thread" => {
                thread_id = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --thread.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            "--scope" => {
                scope = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --scope.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            "--fallback-turn" => {
                fallback_turn_id = Some(
                    args.get(idx + 1)
                        .ok_or_else(|| "Missing value after --fallback-turn.".to_owned())?
                        .clone(),
                );
                idx += 2;
            }
            other => return Err(format!("Unknown __review argument `{other}`.")),
        }
    }
    let socket = socket.ok_or_else(|| "__review requires --socket <path>.".to_owned())?;
    Ok(CliAction::Review {
        socket,
        pane_id,
        env_id,
        thread_id,
        scope,
        fallback_turn_id,
    })
}

fn parse_review_scope_flag(raw: Option<&str>) -> Option<penguins::review::ReviewScope> {
    let raw = raw?.trim();
    match raw {
        "auto" => Some(penguins::review::ReviewScope::Auto),
        "uncommitted" => Some(penguins::review::ReviewScope::Uncommitted),
        "since-review" => Some(penguins::review::ReviewScope::SinceReview),
        "branch" => Some(penguins::review::ReviewScope::Branch { base_ref: None }),
        other => other
            .strip_prefix("branch:")
            .map(|base| penguins::review::ReviewScope::Branch {
                base_ref: Some(base.to_owned()),
            }),
    }
}

fn format_help() -> String {
    format!(
        "\
Penguins {} — tmux-backed terminal workspace and alt-screen TUI for T3 Code

USAGE:
  penguins [OPTIONS]
  penguins <T3_SUBCOMMAND> [ARGS...]
  penguins t3 [ARGS...]

OPTIONS:
  -p, --project <PATH>     Focus or open the project at PATH
      --resume             Resume the last active Penguins window without switching projects
      --no-tmux            Run a single standalone alt-screen Thread pane without tmux
  -L, --tmux-socket <NAME> Use an isolated tmux server socket instead of the default server
      --session <NAME>     Override the tmux session name (default: penguins)
  -V, --version            Print version
  -h, --help               Print this help

{}",
        env!("CARGO_PKG_VERSION"),
        t3_cli::help_section()
    )
}

fn print_help() {
    println!("{}", format_help());
}

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn spawn_hub_if_needed(
    socket: &Path,
    session: &str,
    tmux_socket: Option<&str>,
) -> Result<(), String> {
    if is_hub_running(socket) {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| format!("locate penguins binary: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("__hub")
        .arg("--socket")
        .arg(socket)
        .arg("--session")
        .arg(session);
    if let Some(sock) = tmux_socket {
        cmd.arg("-L").arg(sock);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("start Penguins Hub daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(mut client) = UnixSocketHubClient::connect(socket)
            && matches!(client.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "Timed out waiting for Penguins Hub daemon at {}. Is T3 Code running?",
        socket.display()
    ))
}

fn thread_exists_in_nodes(nodes: &[SidebarThreadNode], target_id: &str) -> bool {
    nodes.iter().any(|n| {
        (n.meta.thread_id == target_id && n.meta.is_top_level())
            || thread_exists_in_nodes(&n.children, target_id)
    })
}

fn validate_cold_resume_view(
    saved: Option<&LastWorkspaceView>,
    snapshot: &SidebarSnapshot,
) -> (String, Option<String>, Option<String>) {
    let Some(last) = saved else {
        return ("local".to_owned(), None, None);
    };
    let env_valid = last.env_id.is_empty()
        || snapshot.environments.is_empty()
        || snapshot.environments.iter().any(|e| e.id == last.env_id);
    if !env_valid {
        return ("local".to_owned(), None, None);
    }
    let env_id = if last.env_id.is_empty() {
        "local".to_owned()
    } else {
        last.env_id.clone()
    };
    let env_projects: Vec<&SidebarProjectNode> = snapshot
        .projects
        .iter()
        .filter(|p| p.env_id == env_id)
        .collect();
    let project_id = last
        .project_id
        .as_deref()
        .filter(|pid| env_projects.iter().any(|p| p.id == *pid))
        .map(str::to_owned);
    let thread_id = last
        .thread_id
        .as_deref()
        .filter(|tid| {
            env_projects
                .iter()
                .any(|p| thread_exists_in_nodes(&p.threads, tid))
        })
        .map(str::to_owned);
    (env_id, project_id, thread_id)
}

#[allow(clippy::too_many_arguments)]
fn prepare_tmux_launch<R: TmuxRunner>(
    cwd: &Path,
    project: Option<&str>,
    resume: bool,
    tmux_socket: Option<&str>,
    session: &str,
    hub_socket: &Path,
    config: &Config,
    saved_state: &WorkspaceState,
    exe: &str,
    sidebar_cmd_override: Option<&str>,
    client: &mut dyn HubClient,
    layout: &TmuxLayout<R>,
) -> Result<(), String> {
    let already_running = layout.has_session();
    // Live `--resume` attaches directly to the surviving tmux layout without reading global
    // `last_workspace`, selecting any window, recovering sidebars, or sending any switch event.
    if already_running && resume {
        return Ok(());
    }

    let snapshot = match client.request(HubRequest::GetSidebarSnapshot) {
        Ok(HubResponse::Sidebar(snap)) => snap,
        _ => SidebarSnapshot::default(),
    };
    let registered: Vec<RegisteredProject> = snapshot
        .projects
        .iter()
        .filter(|p| p.env_id == "local")
        .map(|p| RegisteredProject {
            id: p.id.clone(),
            root: PathBuf::from(&p.workspace_root),
        })
        .collect();

    let scope = WorkspaceState::tmux_scope_key(tmux_socket, session);
    let launch_target = resolve_launch_target(cwd, project, resume, &registered);
    // Saved view is consulted ONLY during cold reconstruction (`!already_running && resume`),
    // scoped to this `(tmux_socket, session)`, and validated against the live snapshot.
    let (initial_env_id, initial_project_id, initial_thread_id) = if !already_running && resume {
        let (env_id, valid_proj, valid_thread) =
            validate_cold_resume_view(saved_state.last_workspace_for_scope(&scope), &snapshot);
        let project_id = valid_proj.or_else(|| registered.first().map(|p| p.id.clone()));
        (env_id, project_id, valid_thread)
    } else {
        let project_id = match &launch_target {
            LaunchTarget::Project(pid) => Some(pid.clone()),
            LaunchTarget::Resume => registered.first().map(|p| p.id.clone()),
        };
        ("local".to_owned(), project_id, None)
    };

    let project_flag = initial_project_id
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| format!(" --project {}", posix_quote(p)))
        .unwrap_or_default();
    let thread_flag = initial_thread_id
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" --thread {}", posix_quote(t)))
        .unwrap_or_default();

    let quoted_exe = posix_quote(exe);
    let quoted_socket = posix_quote(&hub_socket.to_string_lossy());
    let sidebar_cmd = sidebar_cmd_override
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{quoted_exe} __sidebar --socket {quoted_socket}"));
    let thread_cmd = format!(
        "{quoted_exe} __thread --socket {quoted_socket} --pane-id browse --env {}{project_flag}{thread_flag} --scope {}",
        posix_quote(&initial_env_id),
        posix_quote(&scope),
    );

    let had_browse_window = already_running && layout.has_browse_window();
    let browse_win_key = WorkspaceState::scoped_window_key(tmux_socket, session, "browse");
    let browse_sidebar_visible = saved_state.window_sidebar_is_visible(&browse_win_key);
    let browse_sidebar_width =
        saved_state.window_sidebar_width_or(&browse_win_key, config.sidebar_width);
    layout.ensure_browse_window_with_sidebar(
        cwd,
        &sidebar_cmd,
        &thread_cmd,
        browse_sidebar_width,
        browse_sidebar_visible,
    )?;

    if already_running {
        // Plain reattach resolves `browse` by `@penguins_window_role` to its actual `@window_id`
        // (even if renamed) and checks selection errors BEFORE any mutation.
        let browse_win_id = layout
            .browse_window_id()
            .ok_or_else(|| "Browse window not found in tmux session.".to_owned())?;
        layout.select_window_id(&browse_win_id)?;
        if had_browse_window {
            let expected_visible = layout
                .window_sidebar_visible(Some(&browse_win_id))
                .unwrap_or(browse_sidebar_visible);
            if expected_visible
                && layout
                    .sidebar_pane_in_window(Some(&browse_win_id))
                    .is_none()
            {
                let width = layout
                    .window_sidebar_width(Some(&browse_win_id))
                    .unwrap_or(browse_sidebar_width);
                layout.ensure_sidebar_in_window(Some(&browse_win_id), cwd, &sidebar_cmd, width)?;
            }
            client.request(HubRequest::BindClientWindow {
                window_id: Some(browse_win_id),
                tmux_pane_id: None,
            })?;
            let target_project_id = match &launch_target {
                LaunchTarget::Project(pid) => pid.clone(),
                LaunchTarget::Resume => {
                    registered.first().map(|p| p.id.clone()).unwrap_or_default()
                }
            };
            // Always open welcome New chat (with startup art) on plain reattach; reuse
            // `SidebarAction::NewThread` with an optional default field so legacy daemons ignore
            // `show_startup_art` and still open New chat instead of rejecting the request.
            client.request(HubRequest::SidebarAction(SidebarAction::NewThread {
                env_id: "local".into(),
                project_id: target_project_id,
                show_startup_art: true,
            }))?;
        }
    }

    Ok(())
}

fn run_launch(
    project: Option<String>,
    resume: bool,
    no_tmux: bool,
    tmux_socket: Option<String>,
    session: String,
) -> Result<(), String> {
    let config = Config::load_default();
    let cwd = std::env::current_dir().map_err(|e| format!("read current directory: {e}"))?;

    if no_tmux || !tmux_available() {
        let env = LocalEnvironment::discover().map_err(|e| e.to_string())?;
        let target_root = project.or_else(|| Some(cwd.to_string_lossy().into_owned()));
        return run_standalone(Box::new(env), config, target_root, resume);
    }

    let hub_socket = socket_path(tmux_socket.as_deref(), &session)?;
    spawn_hub_if_needed(&hub_socket, &session, tmux_socket.as_deref())?;

    let mut client = UnixSocketHubClient::connect(&hub_socket)?;
    let saved_state = WorkspaceState::load_default();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "penguins".to_owned());
    let runner = RealTmux {
        socket: tmux_socket.clone(),
    };
    let layout = TmuxLayout::new(runner, session.clone());
    prepare_tmux_launch(
        &cwd,
        project.as_deref(),
        resume,
        tmux_socket.as_deref(),
        &session,
        &hub_socket,
        &config,
        &saved_state,
        &exe,
        None,
        &mut client,
        &layout,
    )?;

    let inside_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    layout.attach(inside_tmux)
}

fn decode_penguins_args(raw_args: &[OsString]) -> Result<Vec<String>, String> {
    raw_args
        .iter()
        .map(|arg| {
            arg.to_str().map(str::to_owned).ok_or_else(|| {
                "Non-UTF-8 arguments are not supported by Penguins options. Use `penguins t3 ...` to forward raw arguments to the installed `t3` CLI.".to_owned()
            })
        })
        .collect()
}

fn run() -> Result<ExitCode, String> {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(t3_args) = t3_cli::extract_passthrough_args(&raw_args) {
        return t3_cli::exec_passthrough(&t3_args);
    }
    let args = decode_penguins_args(&raw_args)?;
    match parse_args(&args)? {
        CliAction::Version => {
            println!("penguins {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Help => {
            print_help();
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Launch {
            project,
            resume,
            no_tmux,
            tmux_socket,
            session,
        } => {
            run_launch(project, resume, no_tmux, tmux_socket, session)?;
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Hub {
            socket,
            session,
            tmux_socket,
        } => {
            let config = Config::load_default();
            let env = LocalEnvironment::discover().map_err(|e| e.to_string())?;
            let (remotes, warnings) =
                penguins::env::remote::load_remote_environments(&config.environments);
            for warning in warnings {
                eprintln!("penguins: {}", terminal_text(&warning));
            }
            let mut environments: Vec<Box<dyn penguins::env::Environment>> =
                Vec::with_capacity(1 + remotes.len());
            environments.push(Box::new(env));
            environments.extend(remotes);
            let runner = Box::new(RealTmux {
                socket: tmux_socket.clone(),
            });
            let server = HubServer::new(socket, environments)
                .with_tmux(session, runner)
                .with_tmux_socket(tmux_socket)
                .with_sidebar_width(config.sidebar_width);
            server.run()?;
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Sidebar { socket } => {
            let config = Config::load_default();
            let client = UnixSocketHubClient::connect(&socket)?;
            run_sidebar_loop(Box::new(client), config)?;
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Thread {
            socket,
            pane_id,
            env_id,
            thread_id,
            project_id,
            scope,
        } => {
            let config = Config::load_default();
            let client = UnixSocketHubClient::connect(&socket)?;
            run_thread_pane_loop_scoped(
                Box::new(client),
                config,
                pane_id,
                env_id,
                thread_id,
                project_id,
                scope,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Review {
            socket,
            pane_id,
            env_id,
            thread_id,
            scope,
            fallback_turn_id,
        } => {
            let config = Config::load_default();
            let client = UnixSocketHubClient::connect(&socket)?;
            run_review_pane_loop(
                Box::new(client),
                config,
                pane_id,
                env_id,
                thread_id,
                parse_review_scope_flag(scope.as_deref()),
                fallback_turn_id,
            )?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("penguins: {}", terminal_text(&error));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
