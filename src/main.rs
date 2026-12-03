mod commands;
mod files;
mod history;
mod live;
mod markdown;
mod models;
mod overlay;
mod requests;
mod skills;
mod t3;
mod theme;
mod ui;
mod watch;

use commands::{Command, Intent};
use files::FileIndex;
use history::{SessionHeaderMeta, StatusCardMeta};
use live::{DispatchError, LiveConnection};
use models::{ContextUsage, ModelChoice};
use overlay::{
    ActivityInspector, CatalogPickerOverlay, Overlay, OverlayResult, ProjectChoice,
    ProjectPickerOverlay, ThreadPickerOverlay,
};
use requests::{Input, PendingRequests, Request, RequestTrigger, Response, ResponseOutcome};
use skills::SkillIndex;
use std::collections::HashMap;
use std::process::ExitCode;
use theme::Theme;
use ui::{Action, Composer, HudState, Mode, Output, PromptHistory, Ui};
use watch::{HistorySink, Watch};

#[derive(PartialEq, Eq, Hash)]
enum DraftKey {
    Thread(String),
    NewThread(String),
}

struct Session {
    project: String,
    active: Option<t3::Thread>,
    threads: Vec<t3::Thread>,
    output: Output,
    sink: Option<HistorySink>,
    watch: Option<Watch>,
    pending_requests: PendingRequests,
    next_model: Option<ModelChoice>,
    context_usage: Option<ContextUsage>,
    theme: Theme,
    header_width: usize,
}

impl Session {
    fn new(project: String, output: Output, theme: Theme, header_width: usize) -> Self {
        let sink = output.sink();
        Self {
            project,
            active: None,
            threads: Vec::new(),
            output,
            sink,
            watch: None,
            pending_requests: PendingRequests::default(),
            next_model: None,
            context_usage: None,
            theme,
            header_width,
        }
    }

    fn project_name(&self) -> String {
        std::path::Path::new(&self.project)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.project)
            .to_owned()
    }

    fn active_provider(&self) -> Option<String> {
        self.active
            .as_ref()
            .and_then(|t| t.provider_instance_id.clone())
    }

    fn emit_header(&self, project_open: bool) {
        let active = self.active.as_ref();
        let live_status = self
            .watch
            .as_ref()
            .map(Watch::status)
            .filter(|s| !s.is_empty())
            .or_else(|| active.map(|t| t.status.clone()));
        let meta = SessionHeaderMeta {
            model: active.and_then(|t| t.model.as_deref()),
            provider: active.and_then(|t| t.provider_instance_id.as_deref()),
            runtime_mode: active.and_then(|t| t.runtime_mode.as_deref()),
            directory: &self.project,
            branch: active.and_then(|t| t.branch.as_deref()),
            thread_title: active.map(|t| t.title.as_str()),
            thread_status: live_status.as_deref(),
            project_open,
        };
        self.output.lines(history::session_header(
            &meta,
            self.header_width,
            self.theme,
        ));
    }

    fn open_project(&mut self, project: String) -> t3::Result<()> {
        let threads = t3::list(&project)?;
        let transcript = threads
            .first()
            .map(|thread| t3::show(&thread.thread_id))
            .transpose()?;
        self.project = project;
        self.next_model = None;
        self.context_usage = None;
        self.threads = threads;
        self.active = transcript.as_ref().map(|t| t.thread.clone());
        self.watch = None;
        self.emit_header(true);
        if let Some(transcript) = transcript {
            self.show_transcript(transcript, false);
        }
        Ok(())
    }

    fn show_transcript(&mut self, transcript: t3::Transcript, emit_divider: bool) {
        if self.active.as_ref().map(|thread| &thread.thread_id)
            != Some(&transcript.thread.thread_id)
        {
            self.watch = None;
        }
        let thread = transcript.thread;
        if emit_divider {
            self.output.lines(history::thread_divider(
                &thread.title,
                &thread.status,
                thread.model.as_deref(),
                self.theme,
            ));
        }
        if thread.active_run_id.is_some()
            && self.watch.is_none()
            && let Some(sink) = &self.sink
        {
            match LiveConnection::open().and_then(|connection| {
                Watch::start(
                    thread.thread_id.clone(),
                    self.project.clone(),
                    self.theme,
                    connection,
                    sink.clone(),
                )
            }) {
                Ok(watch) => self.watch = Some(watch),
                Err(error) => self.report_resume_error(&*error),
            }
        }
        // The live snapshot supplies replies for the active run, including text
        // received after the CLI fetched the transcript.
        let resume = thread.active_run_id.as_ref().zip(self.watch.as_ref());
        for message in &transcript.messages {
            if !resume.is_some_and(|(run_id, _)| message.is_reply_to(run_id)) {
                self.print_message(&message.role, &message.text);
            }
        }
        if let Some((run_id, watch)) = resume
            && let Err(error) = watch.follow(run_id.clone(), thread.status.clone())
        {
            self.watch = None;
            for message in &transcript.messages {
                if message.is_reply_to(run_id) {
                    self.print_message(&message.role, &message.text);
                }
            }
            self.report_resume_error(&*error);
        }
        if let (Some(watch), Some(model)) = (&self.watch, thread.model.as_deref()) {
            watch.set_model(model, false);
        }
        self.context_usage = if self.watch.is_none() && self.sink.is_some() {
            LiveConnection::thread_usage(&thread.thread_id)
                .ok()
                .flatten()
        } else {
            None
        };
        if thread.status == "waiting" && self.watch.is_none() {
            self.output.lines(history::info_line(
                "T3 Code is waiting. Use /requests to check for an approval or question.",
                self.theme,
            ));
        }
        self.active = Some(thread);
    }

    fn report_resume_error(&self, error: &dyn std::error::Error) {
        self.output.lines(history::error_line(
            &format!(
                "Could not resume live replies. Use /refresh to try again. {}",
                terminal_text(&error.to_string())
            ),
            self.theme,
        ));
    }

    fn hud_state(&self, project_open: bool) -> HudState {
        let watch_hud = self.watch.as_ref().map(Watch::hud).unwrap_or_default();
        let active = self.active.as_ref();
        let status = if !project_open {
            "no project".to_owned()
        } else if watch_hud.active && !watch_hud.status.is_empty() {
            watch_hud.status.clone()
        } else {
            active.map_or_else(|| "idle".to_owned(), |t| t.status.clone())
        };
        let pending = active.and_then(|thread| {
            self.pending_requests
                .current(&thread.thread_id, &watch_hud.pending_requests)
        });
        let auto_open_request = active.is_some_and(|thread| {
            self.pending_requests
                .automatic(&thread.thread_id, &watch_hud.pending_requests)
                .is_some()
        });
        let running = watch_hud.active
            && !matches!(
                status.as_str(),
                "waiting" | "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
            );
        HudState {
            project_name: self.project_name(),
            project_root: self.project.clone(),
            branch: active.and_then(|t| t.branch.clone()),
            model: watch_hud
                .model
                .or_else(|| self.selected_model().map(str::to_owned)),
            context_usage: watch_hud.context_usage.unwrap_or(self.context_usage),
            thread_title: active.map(|t| t.title.clone()),
            status,
            running,
            elapsed: watch_hud.elapsed,
            activity: watch_hud.activity,
            streaming_preview: watch_hud.streaming_preview,
            queued_prompts: watch_hud.queued_prompts,
            auto_open_request,
            pending_request_summary: pending.map(|r| {
                r.summary()
                    .lines()
                    .next()
                    .unwrap_or("Input requested")
                    .to_owned()
            }),
            project_open,
        }
    }

    fn status_summary(&self) -> String {
        let project = self.project_name();
        match &self.active {
            Some(active) => format!(
                "{} · {} · {}",
                one_line(&project),
                one_line(&active.title),
                one_line(
                    &self
                        .watch
                        .as_ref()
                        .map_or_else(|| active.status.clone(), Watch::status)
                )
            ),
            None => format!("{} · new thread", one_line(&project)),
        }
    }

    fn handle(&mut self, intent: Intent<'_>, ui: &mut Ui, project_open: bool) -> t3::Result<bool> {
        let (definition, argument) =
            match intent {
                Intent::Prompt(prompt) => {
                    if !prompt.trim().is_empty() {
                        self.send(prompt)?;
                    }
                    return Ok(true);
                }
                Intent::Command(definition, argument) if definition.accepts(argument) => {
                    (definition, argument)
                }
                Intent::Command(definition, _) => {
                    return Err(format!("Use {}.", definition.usage()).into());
                }
                Intent::Unknown => return Err(
                    "Unknown command. Use /help. Begin a message with // to send a literal slash."
                        .into(),
                ),
            };

        match definition.command {
            Command::Quit => return Ok(false),
            Command::Help => {
                let entries = commands::help_entries();
                let refs: Vec<(&str, &str)> =
                    entries.iter().map(|(u, h)| (u.as_str(), *h)).collect();
                self.output.lines(history::help_card(&refs, self.theme));
            }
            Command::Stop => self.stop()?,
            Command::New => {
                self.watch = None;
                self.active = None;
                self.next_model = None;
                self.context_usage = None;
                self.output.lines(history::info_line(
                    "Started a fresh thread. Send a message to begin.",
                    self.theme,
                ));
            }
            Command::Threads => {
                if ui.is_interactive() {
                    self.open_thread_picker(ui, project_open)?;
                } else {
                    self.threads = t3::list(&self.project)?;
                    if self.threads.is_empty() {
                        self.output.line("This project has no threads yet.");
                    }
                    for (index, thread) in self.threads.iter().enumerate() {
                        let selected = self
                            .active
                            .as_ref()
                            .is_some_and(|active| active.thread_id == thread.thread_id);
                        let marker = if selected { ">" } else { " " };
                        self.output.line(format_args!(
                            "{marker} {}. {} · {}",
                            index + 1,
                            one_line(&thread.title),
                            one_line(&thread.status)
                        ));
                    }
                }
            }
            Command::Thread => {
                if self.threads.is_empty() {
                    self.threads = t3::list(&self.project)?;
                }
                let index = argument
                    .parse::<usize>()
                    .ok()
                    .and_then(|number| number.checked_sub(1));
                let thread = index
                    .and_then(|index| self.threads.get(index))
                    .ok_or("Use /threads and choose a listed number with /thread <number>.")?;
                self.show_transcript(t3::show(&thread.thread_id)?, true);
            }
            Command::Project => {
                if argument.is_empty() {
                    if ui.is_interactive() {
                        let cwd = current_dir_string()?;
                        self.open_project_picker(ui, &cwd, project_open)?;
                    } else {
                        return Err("Use /project <path>.".into());
                    }
                } else {
                    self.open_project(argument.to_owned())?;
                }
            }
            Command::AddProject => {
                let path = current_dir_string()?;
                t3::add_project(&path)?;
                self.open_project(path)?;
            }
            Command::Status => {
                let hud = self.hud_state(project_open);
                let active = self.active.as_ref();
                let activity_count = self.watch.as_ref().map_or(0, |w| w.activity_log().len());
                let meta = StatusCardMeta {
                    project_name: &hud.project_name,
                    project_root: &self.project,
                    branch: hud.branch.as_deref(),
                    thread_title: hud.thread_title.as_deref(),
                    thread_id: active.map(|t| t.thread_id.as_str()),
                    status: &hud.status,
                    model: hud.model.as_deref(),
                    provider: active.and_then(|t| t.provider_instance_id.as_deref()),
                    runtime_mode: active.and_then(|t| t.runtime_mode.as_deref()),
                    activity_count,
                    queued_count: hud.queued_prompts.len(),
                    pending_requests: usize::from(hud.pending_request_summary.is_some()),
                };
                self.output
                    .lines(history::status_card(&meta, ui.terminal_width(), self.theme));
            }
            Command::Model => self.select_model(argument, ui, project_open)?,
            Command::Skills => unreachable!("skills are handled by the input loop"),
            Command::Activity => {
                if ui.is_interactive() {
                    self.open_activity(ui)?;
                } else {
                    self.output.lines(history::info_line(
                        "Activity inspector requires an interactive terminal.",
                        self.theme,
                    ));
                }
            }
            Command::Clear => {
                ui.clear_screen()?;
                self.emit_header(project_open);
            }
            Command::Refresh => {
                if let Some(active) = &self.active {
                    self.show_transcript(t3::show(&active.thread_id)?, true);
                } else {
                    self.output.lines(history::info_line(
                        "No active thread. Use /threads to choose one.",
                        self.theme,
                    ));
                }
            }
            Command::Requests => unreachable!("requests are handled by the input loop"),
        }
        Ok(true)
    }

    fn selected_model(&self) -> Option<&str> {
        match &self.active {
            Some(thread) => thread.model.as_deref(),
            None => self.next_model.as_ref().map(|model| model.slug.as_str()),
        }
    }

    fn select_model(&mut self, argument: &str, ui: &mut Ui, project_open: bool) -> t3::Result<()> {
        let models = LiveConnection::models()?;
        if models.is_empty() {
            self.output.lines(history::info_line(
                "T3 Code has no available models.",
                self.theme,
            ));
            return Ok(());
        }

        let selected = if argument.is_empty() && ui.is_interactive() {
            let current = match &self.active {
                Some(thread) => thread
                    .provider_instance_id
                    .as_ref()
                    .zip(thread.model.as_ref())
                    .map(|(provider, model)| format!("{provider}/{model}")),
                None => self.next_model.as_ref().map(ModelChoice::qualified_name),
            };
            let mut overlay =
                Overlay::ModelPicker(CatalogPickerOverlay::models(&models, current.as_deref()));
            let OverlayResult::Model(key) =
                ui.run_overlay(&mut overlay, || self.hud_state(project_open))?
            else {
                return Ok(());
            };
            models
                .into_iter()
                .find(|model| model.qualified_name() == key)
                .ok_or("The selected model is unavailable.")?
        } else if argument.is_empty() {
            for model in models {
                self.output
                    .line(format_args!("{} · {}", model.qualified_name(), model.name));
            }
            return Ok(());
        } else if let Some(model) = models
            .iter()
            .find(|model| model.qualified_name() == argument)
        {
            model.clone()
        } else {
            let mut matches = models.into_iter().filter(|model| model.slug == argument);
            let model = matches
                .next()
                .ok_or("Unknown model. Use /model to see available models.")?;
            if matches.next().is_some() {
                return Err(
                    "More than one provider offers that model. Use /model provider/model.".into(),
                );
            }
            model
        };

        let name = format!("{} · {}", selected.provider_name, selected.name);
        let notice = if let Some(thread) = &mut self.active {
            let provider_changed =
                thread.provider_instance_id.as_deref() != Some(&selected.instance_id);
            if provider_changed || thread.model.as_deref() != Some(&selected.slug) {
                LiveConnection::set_model(&thread.thread_id, &selected)?;
                thread.provider_instance_id = Some(selected.instance_id);
                if let Some(watch) = &self.watch {
                    watch.set_model(&selected.slug, provider_changed);
                }
                thread.model = Some(selected.slug);
                if provider_changed {
                    self.context_usage = None;
                }
            }
            format!("Selected {name} for this thread.")
        } else {
            self.next_model = Some(selected);
            format!("Selected {name} for the next thread.")
        };
        self.output.lines(history::info_line(&notice, self.theme));
        Ok(())
    }

    fn open_thread_picker(&mut self, ui: &mut Ui, project_open: bool) -> t3::Result<()> {
        self.threads = t3::list(&self.project)?;
        if self.threads.is_empty() {
            self.output.lines(history::info_line(
                "This project has no threads yet. Send a message to start one.",
                self.theme,
            ));
            return Ok(());
        }
        let mut overlay = Overlay::ThreadPicker(ThreadPickerOverlay::new(
            self.threads.clone(),
            self.active.as_ref().map(|t| t.thread_id.clone()),
        ));
        match ui.run_overlay(&mut overlay, || self.hud_state(project_open))? {
            OverlayResult::Thread(thread_id) => {
                self.show_transcript(t3::show(&thread_id)?, true);
            }
            OverlayResult::Cancelled => {}
            _ => {}
        }
        Ok(())
    }

    fn open_project_picker(
        &mut self,
        ui: &mut Ui,
        cwd: &str,
        project_open: bool,
    ) -> t3::Result<bool> {
        let projects = LiveConnection::list_projects().unwrap_or_default();
        let offer_register = !projects.iter().any(|p| p.workspace_root == cwd);
        if projects.is_empty() && !offer_register {
            self.output.lines(history::info_line(
                "No projects available. Use /project <path> or /add-project.",
                self.theme,
            ));
            return Ok(false);
        }
        let mut overlay = Overlay::ProjectPicker(ProjectPickerOverlay::new(
            projects,
            project_open.then(|| self.project.clone()),
            cwd.to_owned(),
            offer_register,
        ));
        match ui.run_overlay(&mut overlay, || self.hud_state(project_open))? {
            OverlayResult::Project(ProjectChoice::Open(root)) => {
                self.open_project(root)?;
                Ok(true)
            }
            OverlayResult::Project(ProjectChoice::RegisterCwd) => {
                t3::add_project(cwd)?;
                self.open_project(cwd.to_owned())?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn open_activity(&self, ui: &mut Ui) -> t3::Result<()> {
        let Some(active) = &self.active else {
            self.output.lines(history::info_line(
                "No active thread. Start or select a thread first.",
                self.theme,
            ));
            return Ok(());
        };
        let items = match &self.watch {
            Some(watch) => {
                let log = watch.activity_log();
                if log.is_empty() {
                    LiveConnection::thread_activity(&active.thread_id).unwrap_or_default()
                } else {
                    log
                }
            }
            None => LiveConnection::thread_activity(&active.thread_id)?,
        };
        ui.suspend_for_alt_screen()?;
        let res = ActivityInspector::run(&active.title, &items, &self.project, self.theme);
        ui.resume_after_alt_screen()?;
        res?;
        Ok(())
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
                self.output.lines(history::info_line(
                    &format!(
                        "Live replies unavailable. Waiting for completed reply. {}",
                        terminal_text(&error.to_string())
                    ),
                    self.theme,
                ));
            }
        }
        let turn = t3::message(&self.project, thread_id, prompt, self.next_model.as_ref())?;
        self.print_message("user", prompt);
        self.record_submission(turn.thread_id, title, turn.status.clone(), None);
        self.context_usage = if self.sink.is_some() {
            self.active.as_ref().and_then(|thread| {
                LiveConnection::thread_usage(&thread.thread_id)
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        if let Some(reply) = turn.reply {
            self.print_message("assistant", &reply);
        } else {
            self.print_turn_status(&turn.status);
        }
        if let Some(error) = turn.error {
            self.print_message("error", &error);
        }
        Ok(())
    }

    fn record_submission(
        &mut self,
        thread_id: String,
        title: String,
        status: String,
        run_id: Option<String>,
    ) {
        if let Some(thread) = &mut self.active {
            thread.status = status;
            thread.active_run_id = run_id;
            return;
        }
        let selected = self.next_model.take();
        let metadata = t3::thread_details(&thread_id).ok();
        self.context_usage = None;
        self.active = Some(t3::Thread {
            thread_id,
            title,
            status,
            active_run_id: run_id,
            project_id: metadata
                .as_ref()
                .and_then(|thread| thread.project_id.clone()),
            provider_instance_id: metadata
                .as_ref()
                .and_then(|thread| thread.provider_instance_id.clone())
                .or_else(|| selected.as_ref().map(|model| model.instance_id.clone())),
            model: metadata
                .as_ref()
                .and_then(|thread| thread.model.clone())
                .or_else(|| selected.map(|model| model.slug)),
            runtime_mode: metadata
                .as_ref()
                .and_then(|thread| thread.runtime_mode.clone()),
            interaction_mode: metadata
                .as_ref()
                .and_then(|thread| thread.interaction_mode.clone()),
            branch: metadata.and_then(|thread| thread.branch),
        });
    }

    fn send_live(
        &mut self,
        prompt: &str,
        title: String,
        connection: Option<LiveConnection>,
    ) -> t3::Result<()> {
        let thread_id = self.active.as_ref().map(|thread| thread.thread_id.as_str());
        let submission = t3::submit(&self.project, thread_id, prompt, self.next_model.as_ref())?;
        self.print_message("user", prompt);
        let queued = submission.delivery.as_deref() == Some("queued");
        let status = if queued { "queued" } else { "running" }.to_owned();
        self.record_submission(
            submission.thread_id.clone(),
            title,
            status.clone(),
            submission.run_id.clone(),
        );
        let Some(run_id) = submission.run_id else {
            self.output.lines(history::info_line(
                "T3 Code accepted the message. Use /refresh to check the thread.",
                self.theme,
            ));
            return Ok(());
        };
        if queued {
            if let Some(watch) = &self.watch {
                watch.push_queued(prompt.to_owned());
            }
            self.output
                .lines(history::queued_notice(prompt, self.theme));
        }
        match (connection, &self.sink) {
            (Some(connection), Some(sink)) => {
                match Watch::start(
                    submission.thread_id,
                    self.project.clone(),
                    self.theme,
                    connection,
                    sink.clone(),
                ) {
                    Ok(watch) => self.watch = Some(watch),
                    Err(error) => {
                        self.report_resume_error(&*error);
                        return Ok(());
                    }
                }
            }
            (Some(mut connection), None) => {
                if queued {
                    self.output.line("Use /refresh to check the thread.");
                } else {
                    self.output.line("Waiting for T3 Code…");
                    let active = self.active.as_mut().unwrap();
                    match connection.wait(&active.thread_id, &run_id) {
                        Ok(status) => {
                            active.status.clone_from(&status);
                            self.print_turn_status(&status);
                        }
                        Err(error) => {
                            active.status = "unknown".to_owned();
                            self.output.line(format_args!(
                                "Live replies stopped. Use /refresh to check the thread. {}",
                                terminal_text(&error.to_string())
                            ));
                        }
                    }
                }
                return Ok(());
            }
            (None, _) => {}
        }
        if let Some(watch) = &self.watch
            && let Err(error) = watch.follow(run_id, status)
        {
            self.watch = None;
            self.report_resume_error(&*error);
        }
        Ok(())
    }

    fn print_turn_status(&self, status: &str) {
        if status == "waiting" {
            self.output.lines(history::info_line(
                "This thread needs input in T3 Code. Use /refresh here after responding.",
                self.theme,
            ));
        } else if status != "completed" {
            self.output.lines(history::info_line(
                &format!("Turn {}.", one_line(status)),
                self.theme,
            ));
        }
    }

    fn stop(&self) -> t3::Result<()> {
        let Some(thread) = &self.active else {
            self.output
                .lines(history::info_line("No active thread.", self.theme));
            return Ok(());
        };
        let Some(run_id) = t3::active_run(&thread.thread_id)? else {
            self.output
                .lines(history::info_line("No active turn to stop.", self.theme));
            return Ok(());
        };
        LiveConnection::stop(&thread.thread_id, &run_id)?;
        self.output.lines(history::info_line(
            "T3 Code accepted the stop request. Queued follow-ups are held.",
            self.theme,
        ));
        Ok(())
    }

    fn handle_request(
        &mut self,
        ui: &mut Ui,
        trigger: RequestTrigger,
        project_open: bool,
    ) -> t3::Result<bool> {
        let Some(active) = &self.active else {
            return Ok(false);
        };
        let thread_id = &active.thread_id;
        let live = self
            .watch
            .as_ref()
            .map(Watch::pending_requests)
            .unwrap_or_default();
        let selection = self.pending_requests.select(
            thread_id,
            &live,
            trigger,
            LiveConnection::pending_requests,
        )?;
        if let Some(id) = selection.resolved.as_deref() {
            if let Some(watch) = self.watch.as_ref() {
                watch.mark_request_resolved(id);
            }
            self.output.lines(history::info_line(
                "That request is no longer pending.",
                self.theme,
            ));
        }
        let Some(request) = selection.request else {
            return Ok(false);
        };
        let id = request.id();
        let response = match self.read_request(ui, &request, project_open)? {
            Input::Answer(response) => response,
            Input::Back => {
                self.pending_requests.defer(thread_id, id);
                return Ok(true);
            }
            Input::Stop => {
                self.stop()?;
                return Ok(true);
            }
        };

        let outcome = self.pending_requests.respond(
            thread_id,
            id,
            response,
            LiveConnection::pending_requests,
            LiveConnection::respond,
        );
        let notice = match outcome {
            ResponseOutcome::Accepted | ResponseOutcome::Resolved => {
                if let Some(watch) = self.watch.as_ref() {
                    watch.mark_request_resolved(id);
                }
                if matches!(outcome, ResponseOutcome::Accepted) {
                    "Response accepted by T3 Code."
                } else {
                    "That request is no longer pending."
                }
            }
            ResponseOutcome::CheckFailed(error) => {
                return Err(format!(
                    "Could not check the pending request. Use /requests to retry. {error}"
                )
                .into());
            }
            ResponseOutcome::SendFailed(DispatchError::Unconfirmed(error)) => {
                return Err(format!("T3 Code did not confirm delivery of the response. Use /requests to check and retry. {error}").into());
            }
            ResponseOutcome::SendFailed(DispatchError::BeforeSend(error)) => {
                return Err(format!(
                    "Could not send the response. Use /requests to retry. {error}"
                )
                .into());
            }
            ResponseOutcome::SendFailed(error @ DispatchError::Rejected(_)) => {
                return Err(error.into());
            }
        };
        self.output.lines(history::info_line(notice, self.theme));
        Ok(true)
    }

    fn read_request(
        &self,
        ui: &mut Ui,
        request: &Request,
        project_open: bool,
    ) -> t3::Result<Input<Response>> {
        let saved = self.active.as_ref().and_then(|thread| {
            self.pending_requests
                .saved_response(&thread.thread_id, request.id())
        });
        if !ui.is_interactive() {
            self.output.line(format_args!("\n{}", request.summary()));
            return match saved {
                Some(response) => Ok(
                    match requests::retry_plain(&self.output, || self.status_summary())? {
                        Input::Answer(()) => Input::Answer(response.clone()),
                        Input::Back => Input::Back,
                        Input::Stop => Input::Stop,
                    },
                ),
                None => request.response_plain(&self.output, || self.status_summary()),
            };
        }

        let mut overlay = if saved.is_some() {
            Overlay::retry_request(request)
        } else {
            Overlay::from_request(request)
        };
        let result = ui.run_overlay(&mut overlay, || self.hud_state(project_open))?;
        Ok(match (saved, result) {
            (Some(response), OverlayResult::RetryResponse) => Input::Answer(response.clone()),
            (None, OverlayResult::Approval(response) | OverlayResult::Question(response)) => {
                Input::Answer(response)
            }
            _ => Input::Back,
        })
    }

    fn draft_key(&self) -> DraftKey {
        match &self.active {
            Some(thread) => DraftKey::Thread(thread.thread_id.clone()),
            None => DraftKey::NewThread(self.project.clone()),
        }
    }

    fn print_message(&self, role: &str, message: &str) {
        match role {
            "user" => self
                .output
                .lines(history::user_message(message, self.theme)),
            "assistant" => self
                .output
                .lines(history::assistant_message(message, self.theme)),
            "error" => self.output.lines(history::error_line(message, self.theme)),
            _ => self.output.lines(history::info_line(
                &format!("{}: {}", one_line(role), message),
                self.theme,
            )),
        }
    }
}

fn current_dir_string() -> t3::Result<String> {
    std::env::current_dir()?
        .into_os_string()
        .into_string()
        .map_err(|_| "The current directory is not valid UTF-8.".into())
}

pub fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

pub fn one_line(text: &str) -> String {
    terminal_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn run() -> t3::Result<()> {
    let project_arg = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => ".".to_owned(),
        [flag] if matches!(flag.as_str(), "-V" | "--version") => {
            println!("penguins {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            println!(
                "Usage: penguins [--project <id-or-path>]\n\n{}",
                commands::help()
            );
            return Ok(());
        }
        [flag, project] if flag == "--project" => project.clone(),
        _ => return Err("Usage: penguins [--project <id-or-path>]".into()),
    };
    let explicit_project = project_arg != ".";
    let cwd = current_dir_string()?;
    let project = if explicit_project {
        project_arg
    } else {
        cwd.clone()
    };

    let theme = Theme::detect();
    let (mut ui, output) = Ui::open(theme)?;
    let mut session = Session::new(project.clone(), output.clone(), theme, ui.terminal_width());
    let mut project_open = true;
    if let Err(error) = session.open_project(project) {
        session.emit_header(false);
        output.lines(history::error_line(&error.to_string(), theme));
        output.lines(history::info_line(
            "Select a project or use /add-project to register this folder.",
            theme,
        ));
        project_open = false;
        if ui.is_interactive()
            && let Ok(true) = session.open_project_picker(&mut ui, &cwd, false)
        {
            project_open = true;
        }
    }

    let mut drafts = HashMap::<_, Composer>::new();
    let mut prompt_history = PromptHistory::default();
    let mut file_index = FileIndex::new(session.project.clone());
    let mut skill_index = SkillIndex::new(session.project.clone(), session.active_provider());

    loop {
        file_index.set_root(session.project.clone());
        skill_index.set_context(session.project.clone(), session.active_provider());
        let draft = drafts.entry(session.draft_key()).or_default();
        let placeholder = if project_open {
            "Ask Penguins anything… (/ commands, $ skills, @ files)"
        } else {
            "Use /project or /add-project to open a workspace…"
        };
        let action = ui.read(
            draft,
            Mode::Composer { project_open },
            placeholder,
            || session.hud_state(project_open),
            &mut file_index,
            &mut skill_index,
            &mut prompt_history,
        )?;

        let (line, command_mode) = match action {
            Action::Submit(line) => (line, false),
            Action::CommandPalette => {
                let mut command = Composer::new("/");
                match ui.read(
                    &mut command,
                    Mode::Command { project_open },
                    "Type a /command…",
                    || session.hud_state(project_open),
                    &mut file_index,
                    &mut skill_index,
                    &mut prompt_history,
                )? {
                    Action::Submit(line) => (line, true),
                    Action::OpenThreadPicker => {
                        if let Err(error) = session.open_thread_picker(&mut ui, project_open) {
                            output.lines(history::error_line(&error.to_string(), theme));
                        }
                        continue;
                    }
                    Action::OpenActivity => {
                        if let Err(error) = session.open_activity(&mut ui) {
                            output.lines(history::error_line(&error.to_string(), theme));
                        }
                        continue;
                    }
                    Action::ClearScreen => {
                        ui.clear_screen()?;
                        session.emit_header(project_open);
                        continue;
                    }
                    Action::Exit => return Ok(()),
                    _ => continue,
                }
            }
            Action::OpenRequest => {
                if let Err(error) =
                    session.handle_request(&mut ui, RequestTrigger::Automatic, project_open)
                {
                    output.lines(history::error_line(&error.to_string(), theme));
                }
                continue;
            }
            Action::OpenThreadPicker => {
                if let Err(error) = session.open_thread_picker(&mut ui, project_open) {
                    output.lines(history::error_line(&error.to_string(), theme));
                }
                continue;
            }
            Action::OpenActivity => {
                if let Err(error) = session.open_activity(&mut ui) {
                    output.lines(history::error_line(&error.to_string(), theme));
                }
                continue;
            }
            Action::Interrupt => {
                if let Err(error) = session.stop() {
                    output.lines(history::error_line(&error.to_string(), theme));
                }
                continue;
            }
            Action::ClearScreen => {
                ui.clear_screen()?;
                session.emit_header(project_open);
                continue;
            }
            Action::Back => continue,
            Action::Exit => return Ok(()),
        };

        let intent = commands::parse(&line);
        let is_command = !matches!(intent, Intent::Prompt(_));
        if is_command && !command_mode {
            *draft = Composer::default();
        }

        if !intent.available(project_open) {
            output.lines(history::info_line("Open a project before chatting.", theme));
            continue;
        }
        if command_mode && !is_command {
            output.lines(history::info_line("Choose a slash command.", theme));
            continue;
        }

        let explicit_request =
            matches!(intent, Intent::Command(entry, "") if entry.command == Command::Requests);
        if explicit_request || !is_command {
            let trigger = if explicit_request {
                RequestTrigger::Explicit
            } else {
                RequestTrigger::Send
            };
            match session.handle_request(&mut ui, trigger, project_open) {
                Ok(true) => continue,
                Err(error) => {
                    output.lines(history::error_line(&error.to_string(), theme));
                    continue;
                }
                Ok(false) if explicit_request => {
                    output.lines(history::info_line(
                        "No pending approval or question.",
                        theme,
                    ));
                    continue;
                }
                Ok(false) => {}
            }
        }

        if matches!(intent, Intent::Command(entry, "") if entry.command == Command::Skills) {
            let skills = skill_index.all().to_vec();
            if skills.is_empty() {
                output.lines(history::info_line("No skills found.", theme));
            } else if ui.is_interactive() {
                let mut overlay = Overlay::SkillPicker(CatalogPickerOverlay::skills(skills));
                if let OverlayResult::Skill(name) =
                    ui.run_overlay(&mut overlay, || session.hud_state(project_open))?
                {
                    draft.append_skill(&name);
                }
            } else {
                for skill in &skills {
                    if skill.description.is_empty() {
                        output.line(format_args!("${}", skill.name));
                    } else {
                        output.line(format_args!("${:<20} {}", skill.name, skill.description));
                    }
                }
            }
            continue;
        }

        let opens_project = matches!(
            intent,
            Intent::Command(entry, _) if matches!(entry.command, Command::Project | Command::AddProject)
        );
        let is_prompt = matches!(intent, Intent::Prompt(p) if !p.trim().is_empty());
        match session.handle(intent, &mut ui, project_open) {
            Ok(false) => return Ok(()),
            Ok(true) => {
                if is_prompt {
                    prompt_history.push(&line);
                }
                if !command_mode {
                    *draft = Composer::default();
                }
                if opens_project
                    && !session.project.is_empty()
                    && t3::list(&session.project).is_ok()
                {
                    project_open = true;
                }
            }
            Err(error) => {
                output.lines(history::error_line(&error.to_string(), theme));
            }
        }
        let _ = ui.flush();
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
