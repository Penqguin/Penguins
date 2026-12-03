mod live;
mod t3;
mod watch;

use live::LiveConnection;
use rustyline::error::ReadlineError;
use rustyline::{Cmd, DefaultEditor, ExternalPrinter, KeyEvent};
use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use watch::{Printer, Watch};

const HELP: &str = "Enter sends · Alt+Enter adds a line · Ctrl+D exits
/threads         List threads in the current project
/thread <number> Open a thread from the last list
/new             Start a thread with your next message
/project <path>  Switch to a registered project
/add-project     Register and open the current directory
/refresh         Reload the active thread
/quit            Exit Penguins";

struct Session {
    project: String,
    active: Option<t3::Thread>,
    threads: Vec<t3::Thread>,
    printer: Option<Printer>,
    watch: Option<Watch>,
}

impl Session {
    fn new(project: String, printer: Option<Printer>) -> Self {
        Self {
            project,
            active: None,
            threads: Vec::new(),
            printer,
            watch: None,
        }
    }

    fn open_project(&mut self, project: String) -> t3::Result<()> {
        let threads = t3::list(&project)?;
        let transcript = threads
            .first()
            .map(|thread| t3::show(&thread.thread_id))
            .transpose()?;
        self.project = project;
        self.threads = threads;
        self.active = None;
        self.watch = None;
        if let Some(transcript) = transcript {
            self.show_transcript(transcript);
        }
        Ok(())
    }

    fn show_transcript(&mut self, transcript: t3::Transcript) {
        if self.active.as_ref().map(|thread| &thread.thread_id)
            != Some(&transcript.thread.thread_id)
        {
            self.watch = None;
        }
        for message in transcript.messages {
            print_message(&message.role, &message.text);
        }
        self.active = Some(transcript.thread);
    }

    fn handle(&mut self, line: &str) -> t3::Result<bool> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(true);
        }

        let (command, argument) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        match (command, argument.trim()) {
            ("/quit", "") => return Ok(false),
            ("/help", "") => println!("{HELP}"),
            ("/new", "") => {
                self.watch = None;
                self.active = None;
            }
            ("/threads", "") => {
                self.threads = t3::list(&self.project)?;
                if self.threads.is_empty() {
                    println!("This project has no threads yet.");
                }
                for (index, thread) in self.threads.iter().enumerate() {
                    let selected = self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.thread_id == thread.thread_id);
                    let marker = if selected { ">" } else { " " };
                    println!(
                        "{marker} {}. {} · {}",
                        index + 1,
                        one_line(&thread.title),
                        one_line(&thread.status)
                    );
                }
            }
            ("/thread", number) => {
                let index = number
                    .parse::<usize>()
                    .ok()
                    .and_then(|number| number.checked_sub(1));
                let thread = index
                    .and_then(|index| self.threads.get(index))
                    .ok_or("Use /threads and choose a listed number with /thread <number>.")?;
                self.show_transcript(t3::show(&thread.thread_id)?);
            }
            ("/project", path) if !path.is_empty() => self.open_project(path.to_owned())?,
            ("/add-project", "") => {
                let path = std::env::current_dir()?;
                let path = path
                    .to_str()
                    .ok_or("The current directory is not valid UTF-8.")?;
                t3::add_project(path)?;
                self.open_project(path.to_owned())?;
            }
            ("/refresh", "") => {
                if let Some(active) = &self.active {
                    self.show_transcript(t3::show(&active.thread_id)?);
                } else {
                    println!("No active thread. Use /threads to choose one.");
                }
            }
            (command, _) if command.starts_with('/') && !command.starts_with("//") => {
                return Err("Unknown command or invalid arguments. Use /help. Begin a message with // to send a literal slash.".into());
            }
            _ => {
                let prompt = if line.starts_with("//") {
                    &line[1..]
                } else {
                    line
                };
                self.send(prompt)?;
            }
        }
        Ok(true)
    }

    fn send(&mut self, prompt: &str) -> t3::Result<()> {
        let thread_id = self.active.as_ref().map(|thread| thread.thread_id.as_str());
        let title = self
            .active
            .as_ref()
            .map(|thread| thread.title.clone())
            .unwrap_or_else(|| {
                prompt
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("New thread")
                    .trim()
                    .chars()
                    .take(72)
                    .collect()
            });
        if self.watch.is_some() {
            return self.send_live(prompt, title, None);
        }
        match LiveConnection::open() {
            Ok(connection) => {
                return self.send_live(prompt, title, Some(connection));
            }
            Err(error) => {
                eprintln!(
                    "Live replies unavailable. Waiting for the completed reply. {}",
                    terminal_text(&error.to_string())
                );
            }
        }
        let turn = t3::message(&self.project, thread_id, prompt)?;
        self.active = Some(t3::Thread {
            thread_id: turn.thread_id,
            title,
            status: turn.status.clone(),
        });
        if let Some(reply) = turn.reply {
            print_message("assistant", &reply);
        } else {
            Self::print_turn_status(&turn.status);
        }
        if let Some(error) = turn.error {
            print_message("error", &error);
        }
        Ok(())
    }

    fn send_live(
        &mut self,
        prompt: &str,
        title: String,
        connection: Option<LiveConnection>,
    ) -> t3::Result<()> {
        let thread_id = self.active.as_ref().map(|thread| thread.thread_id.as_str());
        let submission = t3::submit(&self.project, thread_id, prompt)?;
        let queued = submission.delivery.as_deref() == Some("queued");
        let status = if queued { "queued" } else { "running" }.to_owned();
        self.active = Some(t3::Thread {
            thread_id: submission.thread_id.clone(),
            title,
            status: status.clone(),
        });
        let Some(run_id) = submission.run_id else {
            println!("T3 Code accepted the message. Use /refresh to check the thread.");
            return Ok(());
        };
        if queued {
            println!("Queued in T3 Code.");
        }
        match (connection, &self.printer) {
            (Some(connection), Some(printer)) => {
                self.watch = Some(Watch::start(
                    submission.thread_id,
                    connection,
                    printer.clone(),
                )?);
            }
            (Some(mut connection), None) => {
                if queued {
                    println!("Use /refresh to check the thread.");
                } else {
                    println!("Waiting for T3 Code…");
                    let active = self.active.as_mut().unwrap();
                    match connection.wait(&active.thread_id, &run_id) {
                        Ok(status) => {
                            Self::print_turn_status(&status);
                            active.status = status;
                        }
                        Err(error) => {
                            active.status = "unknown".to_owned();
                            eprintln!(
                                "Live replies stopped. Use /refresh to check the thread. {}",
                                terminal_text(&error.to_string())
                            );
                        }
                    }
                }
                return Ok(());
            }
            (None, _) => {}
        }
        self.watch.as_ref().unwrap().follow(run_id, status)
    }

    fn print_turn_status(status: &str) {
        if status == "waiting" {
            println!("This thread needs input in T3 Code. Use /refresh here after responding.");
        } else if status != "completed" {
            println!("Turn {}.", one_line(status));
        }
    }

    fn status(&self) -> String {
        match &self.active {
            Some(active) => format!(
                "{} · {} · {}",
                one_line(&self.project),
                one_line(&active.title),
                one_line(
                    &self
                        .watch
                        .as_ref()
                        .map_or_else(|| active.status.clone(), Watch::status)
                )
            ),
            None => format!("{} · new thread", one_line(&self.project)),
        }
    }
}

fn print_message(role: &str, message: &str) {
    println!("\n{}\n{}\n", one_line(role), terminal_text(message));
}

fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn one_line(text: &str) -> String {
    terminal_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn run() -> t3::Result<()> {
    let project = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => ".".to_owned(),
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            println!("Usage: penguins [--project <id-or-path>]\n\n{HELP}");
            return Ok(());
        }
        [flag, project] if flag == "--project" => project.clone(),
        _ => return Err("Usage: penguins [--project <id-or-path>]".into()),
    };
    let project = if project == "." {
        std::env::current_dir()?
            .into_os_string()
            .into_string()
            .map_err(|_| "The current directory is not valid UTF-8.")?
    } else {
        project
    };

    let mut editor = DefaultEditor::new()?;
    editor.bind_sequence(KeyEvent::alt('\r'), Cmd::Newline);
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    if color {
        println!("\x1b[36mpenguins\x1b[0m  ·  /help");
    } else {
        println!("penguins  ·  /help");
    }
    let printer: Option<Printer> = editor.create_external_printer().ok().map(|printer| {
        let printer = Mutex::new(printer);
        Arc::new(move |text| {
            printer
                .lock()
                .unwrap()
                .print(text)
                .map_err(io::Error::other)
        }) as Printer
    });
    let mut session = Session::new(project.clone(), printer);
    let mut project_open = true;
    if let Err(error) = session.open_project(project) {
        eprintln!("{}", terminal_text(&error.to_string()));
        eprintln!("Use /project <id-or-path> or /add-project to open a project.");
        project_open = false;
    }

    loop {
        if project_open {
            println!("{}", session.status());
        }
        match editor.readline(if project_open { "› " } else { "project › " }) {
            Ok(line) => {
                let command = line.split_whitespace().next().unwrap_or_default();
                if !project_open
                    && !matches!(
                        command,
                        "" | "/project" | "/add-project" | "/help" | "/quit"
                    )
                {
                    eprintln!("Open a project before chatting.");
                    continue;
                }
                editor.add_history_entry(&line)?;
                match session.handle(&line) {
                    Ok(false) => return Ok(()),
                    Ok(true) if matches!(command, "/project" | "/add-project") => {
                        project_open = true
                    }
                    Ok(true) => {}
                    Err(error) => eprintln!("{}", terminal_text(&error.to_string())),
                }
            }
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("penguins: {}", terminal_text(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}
