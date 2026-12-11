//! Penguins CLI entrypoint.
//!
//! Dispatches top-level user invocations (default tmux workspace, `--no-tmux`
//! standalone mode, `--project`, `--resume`, optional `-L <tmux-socket>`) as
//! well as internal pane/daemon subcommands (`__hub`, `__sidebar`, `__thread`)
//! spawned inside the `penguins` tmux session.

use penguins::config::Config;
use penguins::env::local::LocalEnvironment;
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::hub::{is_hub_running, socket_path};
use penguins::protocol::{HubClient, HubRequest, HubResponse};
use penguins::terminal_text;
use penguins::tmux::RealTmux;
use penguins::tmux::layout::{LaunchTarget, RegisteredProject, TmuxLayout, resolve_launch_target};
use penguins::tmux::shell::posix_quote;
use penguins::tui::{run_sidebar_loop, run_standalone, run_thread_pane_loop};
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
    },
}

fn parse_args(args: &[String]) -> Result<CliAction, String> {
    match args.first().map(String::as_str) {
        Some("-V" | "--version") => return Ok(CliAction::Version),
        Some("-h" | "--help") => return Ok(CliAction::Help),
        Some("__hub") => return parse_hub_args(&args[1..]),
        Some("__sidebar") => return parse_sidebar_args(&args[1..]),
        Some("__thread") => return parse_thread_args(&args[1..]),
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
                    "Unexpected argument `{other}`. Run `penguins --help` for usage."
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
    })
}

fn print_help() {
    println!(
        "\
Penguins {} — tmux-backed terminal workspace and alt-screen TUI for T3 Code

USAGE:
  penguins [OPTIONS]

OPTIONS:
  -p, --project <PATH>     Focus or open the project at PATH
      --resume             Resume the last active Penguins window without switching projects
      --no-tmux            Run a single standalone alt-screen Thread pane without tmux
  -L, --tmux-socket <NAME> Use an isolated tmux server socket instead of the default server
      --session <NAME>     Override the tmux session name (default: penguins)
  -V, --version            Print version
  -h, --help               Print this help",
        env!("CARGO_PKG_VERSION")
    );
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
        return run_standalone(Box::new(env), config, target_root);
    }

    let hub_socket = socket_path(tmux_socket.as_deref(), &session)?;
    spawn_hub_if_needed(&hub_socket, &session, tmux_socket.as_deref())?;

    let mut client = UnixSocketHubClient::connect(&hub_socket)?;
    let registered: Vec<RegisteredProject> = match client.request(HubRequest::ListProjects {
        env_id: "local".into(),
    }) {
        Ok(HubResponse::Projects(projects)) => projects
            .into_iter()
            .map(|p| RegisteredProject {
                id: p.id,
                root: PathBuf::from(p.workspace_root),
            })
            .collect(),
        _ => Vec::new(),
    };

    let launch_target = resolve_launch_target(&cwd, project.as_deref(), resume, &registered);
    let project_flag = match &launch_target {
        LaunchTarget::Project(project_id) => {
            format!(" --project {}", posix_quote(project_id))
        }
        LaunchTarget::Resume => String::new(),
    };

    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "penguins".to_owned());
    let quoted_exe = posix_quote(&exe);
    let quoted_socket = posix_quote(&hub_socket.to_string_lossy());
    let sidebar_cmd = format!("{quoted_exe} __sidebar --socket {quoted_socket}");
    let thread_cmd = format!(
        "{quoted_exe} __thread --socket {quoted_socket} --pane-id browse --env local{project_flag}"
    );

    let runner = RealTmux {
        socket: tmux_socket,
    };
    let layout = TmuxLayout::new(runner, session);
    let already_running = layout.has_session();
    layout.ensure_browse_window(&cwd, &sidebar_cmd, &thread_cmd, config.sidebar_width)?;

    if already_running && let LaunchTarget::Project(project_id) = &launch_target {
        let _ = client.request(HubRequest::FocusProject {
            env_id: "local".into(),
            project_id: project_id.clone(),
        });
    }

    let inside_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    layout.attach(inside_tmux)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args)? {
        CliAction::Version => {
            println!("penguins {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        CliAction::Help => {
            print_help();
            Ok(())
        }
        CliAction::Launch {
            project,
            resume,
            no_tmux,
            tmux_socket,
            session,
        } => run_launch(project, resume, no_tmux, tmux_socket, session),
        CliAction::Hub {
            socket,
            session,
            tmux_socket,
        } => {
            let config = Config::load_default();
            let env = LocalEnvironment::discover().map_err(|e| e.to_string())?;
            let runner = Box::new(RealTmux {
                socket: tmux_socket,
            });
            let server = HubServer::new(socket, vec![Box::new(env)])
                .with_tmux(session, runner)
                .with_sidebar_width(config.sidebar_width);
            server.run()
        }
        CliAction::Sidebar { socket } => {
            let config = Config::load_default();
            let client = UnixSocketHubClient::connect(&socket)?;
            run_sidebar_loop(Box::new(client), config)
        }
        CliAction::Thread {
            socket,
            pane_id,
            env_id,
            thread_id,
            project_id,
        } => {
            let config = Config::load_default();
            let client = UnixSocketHubClient::connect(&socket)?;
            run_thread_pane_loop(
                Box::new(client),
                config,
                pane_id,
                env_id,
                thread_id,
                project_id,
            )
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("penguins: {}", terminal_text(&error));
            ExitCode::FAILURE
        }
    }
}
