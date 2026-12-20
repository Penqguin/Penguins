use super::{PaneFocus, ThreadPane};
use crate::commands::Command;
use crate::models::format_model_selection;
use crate::one_line;
use crate::protocol::{
    CreateThreadSpec, HubClient, HubRequest, HubResponse, RequestDispatchResult,
    SendDispatchResult, SidebarToggleMode, ThreadCommand, WorkspaceTarget,
};
use crate::requests::Response;
use crate::state::WorkspaceState;
use crate::tui::composer::{ComposerAction, NewThreadOptions};
use crate::tui::modals::{
    ArchiveDeleteModal, CommandPaletteModal, HelpModal, Modal, ModalResult, ModelPickerModal,
    PaletteAction, PendingRequestCard, ProjectModalChoice, ProjectPickerModal, RenameThreadModal,
    SkillPickerModal, WorktreePickerModal,
};

impl ThreadPane {
    pub(super) fn handle_composer_action(
        &mut self,
        action: ComposerAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match action {
            ComposerAction::None => {}
            ComposerAction::Notice(msg) => self.set_toast(msg),
            ComposerAction::Quit => self.should_quit = true,
            ComposerAction::FocusTranscript => {
                self.focus = PaneFocus::Transcript;
                if self.focused_item_idx.is_none() && !self.rendered_items_cache.is_empty() {
                    self.focused_item_idx = Some(self.rendered_items_cache.len() - 1);
                }
            }
            ComposerAction::OpenPalette => {
                self.side_palette_active = false;
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::with_shortcuts(
                    &self.shortcuts.labels,
                )));
            }
            ComposerAction::OpenThreads => self.open_thread_picker(client)?,
            ComposerAction::OpenActivity => self.open_activity_split(client)?,
            ComposerAction::OpenWorktreePicker => self.open_worktree_picker(client)?,
            ComposerAction::OpenBranchPicker => self.open_branch_picker(client)?,
            ComposerAction::OpenProjectPicker => self.open_project_picker(client)?,
            ComposerAction::OpenModelPicker => {
                self.side_model_picker_active = false;
                self.open_model_picker(client)?
            }
            ComposerAction::CycleReasoning => self.cycle_current_reasoning(),
            ComposerAction::CycleRuntimeMode => {
                if !self.composer.new_thread_mode
                    && let Some(snap) = &self.snapshot
                {
                    let next = snap.meta.runtime_mode.next();
                    client.request(HubRequest::ThreadCommand(ThreadCommand::SetRuntimeMode {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        mode: next,
                    }))?;
                }
            }
            ComposerAction::ToggleInteractionMode => {
                if !self.composer.new_thread_mode
                    && let Some(snap) = &self.snapshot
                {
                    let next = snap.meta.interaction_mode.toggle();
                    client.request(HubRequest::ThreadCommand(
                        ThreadCommand::SetInteractionMode {
                            env_id: self.env_id.clone(),
                            thread_id: snap.meta.thread_id.clone(),
                            mode: next,
                        },
                    ))?;
                }
            }
            ComposerAction::SubmitPrompt(prompt) => {
                // ADR-0003: attempting to send a Draft while a pending/deferred request exists
                // reopens that request card without losing the user's Draft.
                if let Some(snap) = &self.snapshot
                    && !snap.pending_requests.is_empty()
                {
                    self.composer.restore_last_draft(&prompt);
                    self.reopen_pending_request();
                    return Ok(());
                }
                let Some(tid) = self.thread_id.clone() else {
                    let options = self.composer.new_options.clone();
                    return self.create_thread_and_send(prompt, options, client);
                };
                self.scroll_to_bottom(client);
                let client_message_id = crate::env::generate_client_message_id();
                match client.request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
                    env_id: self.env_id.clone(),
                    thread_id: tid.clone(),
                    text: prompt.clone(),
                    client_message_id: Some(client_message_id),
                })) {
                    Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                        reason, ..
                    })) => {
                        if self.composer.text().trim().is_empty() {
                            self.composer.restore_last_draft(&prompt);
                        }
                        self.set_toast(format!(
                            "Unconfirmed send (may have arrived; verify before retry): {reason}"
                        ));
                    }
                    Ok(HubResponse::SendOutcome(
                        SendDispatchResult::Rejected { reason }
                        | SendDispatchResult::PreWriteFailed { reason },
                    )) => {
                        self.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Send failed (draft preserved): {reason}"));
                    }
                    Ok(HubResponse::Error(err)) => {
                        self.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Send failed (draft preserved): {err}"));
                    }
                    Err(err) => {
                        self.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Hub disconnected (draft preserved): {err}"));
                    }
                    Ok(_) => {
                        self.state
                            .clear_draft(WorkspaceState::draft_thread_key(&self.env_id, &tid));
                        self.parent_draft_dirty = false;
                        self.flush_workspace_state_toasted();
                    }
                }
            }
            ComposerAction::CreateThread { prompt, options } => {
                self.create_thread_and_send(prompt, options, client)?;
            }
            ComposerAction::SaveQueuedEdit { message_id, text } => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::EditQueued {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        message_id,
                        text,
                    }))?;
                    self.set_toast("Updated queued follow-up");
                }
            }
            ComposerAction::CancelQueued { message_id } => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::CancelQueued {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        message_id,
                    }))?;
                    self.set_toast("Cancelled queued follow-up");
                }
            }
            ComposerAction::ResumeQueue => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::ResumeQueue {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                    }))?;
                    self.set_toast("Resumed held follow-up queue");
                }
            }
            ComposerAction::InterruptTurn => {
                if let Some(snap) = &self.snapshot
                    && let Some(run_id) = snap.meta.active_run_id.clone()
                {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::InterruptTurn {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        run_id,
                        hold_queue: true,
                    }))?;
                    self.set_toast("Interrupting active turn…");
                }
            }
            ComposerAction::UnknownCommand(cmd) => {
                self.set_toast(format!("Unknown command {cmd} (try /help)"));
            }
            ComposerAction::SlashCommand { command, argument } => {
                self.clear_staged_parent_draft_for_command();
                self.handle_slash_command(command, argument, client)?;
            }
        }
        Ok(())
    }

    pub(super) fn handle_slash_command(
        &mut self,
        command: Command,
        argument: String,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match command {
            Command::New => {
                self.switch_thread(self.env_id.clone(), None, self.project_id.clone(), client)?;
                self.set_toast("New chat: configure selectors or type your first message");
            }
            Command::Threads => self.open_thread_picker(client)?,
            Command::Thread => {
                self.open_thread_picker(client)?;
            }
            Command::Tree => self.open_tree(client)?,
            Command::Sidebar => {
                let mode = match argument.to_ascii_lowercase().as_str() {
                    "show" | "on" | "open" => SidebarToggleMode::Show,
                    "hide" | "off" | "close" => SidebarToggleMode::Hide,
                    _ => SidebarToggleMode::Toggle,
                };
                self.toggle_left_sidebar(mode, client)?;
            }
            Command::Side => {
                let lower = argument.to_ascii_lowercase();
                if lower == "new" {
                    self.open_new_side_chat(client)?;
                } else if lower == "show" || lower == "on" || lower == "open" {
                    if !self.side_chat.open {
                        self.toggle_side_chat(client)?;
                    } else {
                        self.side_chat.overlay_dismissed = false;
                        self.side_chat.focused = true;
                        self.sync_side_request_card();
                        self.maybe_report_side_focus_at_bottom(client);
                    }
                } else if lower == "hide" || lower == "off" || lower == "close" {
                    if self.side_chat.open {
                        self.toggle_side_chat(client)?;
                    }
                } else if let Some(rest) = lower.strip_prefix("width") {
                    if let Ok(width) = rest.trim().parse::<u16>() {
                        self.set_side_chat_width(width);
                    } else {
                        self.set_toast("Usage: /side width <columns>");
                    }
                } else {
                    self.toggle_side_chat(client)?;
                }
            }
            Command::Project => {
                if argument.is_empty() {
                    self.open_project_picker(client)?;
                } else {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                        env_id: self.env_id.clone(),
                        path: argument,
                    }))?;
                }
            }
            Command::AddProject => {
                let cwd = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| self.project_root.clone());
                client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                    env_id: self.env_id.clone(),
                    path: cwd,
                }))?;
                self.set_toast("Registered current directory");
            }
            Command::Model => self.open_model_picker(client)?,
            Command::Skills => {
                let skills = self.skill_index.all().to_vec();
                self.modal = Some(Modal::SkillPicker(SkillPickerModal::new(skills)));
            }
            Command::Activity => self.open_activity_split(client)?,
            Command::Requests => self.reopen_pending_request(),
            Command::Refresh => {
                let _ = self.refresh(client);
                self.set_toast("Refreshed transcript");
            }
            Command::Stop => {
                self.handle_composer_action(ComposerAction::InterruptTurn, client)?;
            }
            Command::Status => {
                if let Some(snap) = &self.snapshot {
                    let model = snap
                        .meta
                        .model
                        .as_ref()
                        .map(|m| format_model_selection(m, &self.models))
                        .unwrap_or_else(|| "default".into());
                    self.set_toast(format!(
                        "{} · {} · {}",
                        one_line(&snap.meta.title),
                        snap.attention.state.label(),
                        model
                    ));
                } else if self.thread_id.is_some() {
                    self.set_toast("Thread transcript unavailable");
                } else {
                    self.set_toast("New thread (not yet started)");
                }
            }
            Command::Clear => {
                self.scroll_to_bottom(client);
            }
            Command::Help => {
                self.modal = Some(Modal::Help(HelpModal::with_shortcuts(
                    self.shortcuts.labels.clone(),
                )));
            }
            Command::Quit => {
                self.should_quit = true;
            }
        }
        Ok(())
    }

    pub(super) fn apply_modal_result(
        &mut self,
        result: ModalResult,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match result {
            ModalResult::Model(selection) => {
                if self.side_model_picker_active {
                    self.side_model_picker_active = false;
                    if self.side_chat.new_mode {
                        self.side_chat.composer.new_options.model = Some(selection);
                    } else if let Some(sid) = self.side_chat.selected_id.clone() {
                        client.request(HubRequest::ThreadCommand(ThreadCommand::SetModel {
                            env_id: self.env_id.clone(),
                            thread_id: sid,
                            model: selection,
                        }))?;
                    }
                } else if self.composer.new_thread_mode {
                    self.composer.new_options.model = Some(selection);
                    self.save_project_defaults_from_composer();
                } else if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::SetModel {
                        env_id: self.env_id.clone(),
                        thread_id: tid,
                        model: selection,
                    }))?;
                }
            }
            ModalResult::Worktree(target) => {
                match &target {
                    WorkspaceTarget::NewWorktree { base_ref, .. } => {
                        self.composer.new_options.branch = Some(base_ref.clone());
                    }
                    WorkspaceTarget::CurrentCheckout => {
                        if matches!(
                            self.composer.new_options.workspace,
                            WorkspaceTarget::NewWorktree { .. }
                        ) {
                            self.composer.new_options.branch = None;
                        }
                    }
                }
                self.composer.new_options.workspace = target;
                self.save_project_defaults_from_composer();
            }
            ModalResult::Branch(branch) => {
                if branch.is_empty() {
                    self.composer.new_options.branch = None;
                    if let WorkspaceTarget::NewWorktree { branch_name, .. } =
                        &self.composer.new_options.workspace
                    {
                        self.composer.new_options.workspace = WorkspaceTarget::NewWorktree {
                            base_ref: "HEAD".to_owned(),
                            branch_name: branch_name.clone(),
                        };
                    }
                } else {
                    self.composer.new_options.branch = Some(branch.clone());
                    if let WorkspaceTarget::NewWorktree { branch_name, .. } =
                        &self.composer.new_options.workspace
                    {
                        self.composer.new_options.workspace = WorkspaceTarget::NewWorktree {
                            base_ref: branch,
                            branch_name: branch_name.clone(),
                        };
                    }
                }
                self.save_project_defaults_from_composer();
            }
            ModalResult::Project(choice) => match choice {
                ProjectModalChoice::Open { env_id, project_id } => {
                    self.switch_thread(env_id, None, Some(project_id), client)?;
                }
                ProjectModalChoice::RegisterCwd { env_id, path } => {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::AddProject {
                        env_id,
                        path,
                    }))?;
                    self.set_toast("Registered project directory");
                }
            },
            ModalResult::Skill(name) => {
                if self.side_skill_picker_active {
                    self.side_skill_picker_active = false;
                    self.side_chat.composer.composer.append_skill(&name);
                    self.side_chat.focused = true;
                    self.side_draft_dirty = true;
                    self.schedule_draft_save();
                } else {
                    self.composer.composer.append_skill(&name);
                    self.focus = PaneFocus::Composer;
                    self.parent_draft_dirty = true;
                    self.schedule_draft_save();
                }
            }
            ModalResult::Thread { env_id, thread_id } => {
                self.switch_thread(env_id, Some(thread_id), None, client)?;
            }
            ModalResult::SideChat {
                env_id,
                parent_thread_id,
                side_chat_id,
            } => {
                self.open_parent_with_side_chat(env_id, parent_thread_id, side_chat_id, client)?;
            }
            ModalResult::Rename {
                env_id,
                thread_id,
                title,
            } => {
                match client.request(HubRequest::ThreadCommand(ThreadCommand::RenameThread {
                    env_id,
                    thread_id,
                    title,
                }))? {
                    HubResponse::Error(err) => self.set_toast(err),
                    _ => self.set_toast("Renamed thread"),
                }
            }
            ModalResult::ArchiveDelete {
                env_id,
                thread_id,
                delete,
                remove_clean_worktree,
            } => {
                let cmd = if delete {
                    ThreadCommand::DeleteThread {
                        env_id: env_id.clone(),
                        thread_id: thread_id.clone(),
                        remove_clean_worktree,
                    }
                } else {
                    ThreadCommand::ArchiveThread {
                        env_id: env_id.clone(),
                        thread_id: thread_id.clone(),
                        remove_clean_worktree,
                    }
                };
                match client.request(HubRequest::ThreadCommand(cmd))? {
                    HubResponse::Error(err) => self.set_toast(err),
                    _ => {
                        let cleared_pending = self.side_chat.clear_matching_pending_targets(
                            &env_id,
                            &thread_id,
                            &mut self.state,
                        );
                        if self.env_id == env_id
                            && self.side_chat.selected_id.as_deref() == Some(thread_id.as_str())
                        {
                            self.side_chat
                                .siblings
                                .retain(|n| n.meta.thread_id != thread_id);
                            self.side_chat.unread_ids.remove(&thread_id);
                            self.side_chat.snapshot = None;
                            self.side_chat.request_card = None;
                            self.saved_pending_responses
                                .remove(&(env_id.clone(), thread_id.clone()));
                            let _ = self.subscribe_side_chat(None, client);
                            if let Some(parent_id) = self.thread_id.clone() {
                                if let Some(next_sid) = self
                                    .side_chat
                                    .siblings
                                    .last()
                                    .map(|n| n.meta.thread_id.clone())
                                {
                                    self.side_chat.select_existing(
                                        &env_id,
                                        &parent_id,
                                        &next_sid,
                                        &self.state,
                                    );
                                    let _ = self.subscribe_side_chat(Some(next_sid), client);
                                } else {
                                    let fallback_model =
                                        self.models.first().map(crate::models::default_selection);
                                    self.side_chat.enter_new_side_chat(
                                        &env_id,
                                        &parent_id,
                                        self.snapshot.as_ref(),
                                        fallback_model,
                                        &self.state,
                                    );
                                }
                            } else {
                                self.side_chat.selected_id = None;
                            }
                            self.flush_workspace_state_toasted();
                        } else if cleared_pending {
                            self.flush_workspace_state_toasted();
                        }
                        self.set_toast(if delete {
                            "Deleted thread"
                        } else {
                            "Archived thread"
                        });
                    }
                }
            }
            ModalResult::Palette(action) => self.apply_palette_action(action, client)?,
        }
        Ok(())
    }

    fn apply_palette_action(
        &mut self,
        action: PaletteAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let for_side = self.side_palette_active && self.side_chat.open;
        self.side_palette_active = false;
        if for_side {
            match action {
                PaletteAction::SelectModel => {
                    return self
                        .handle_side_composer_action(ComposerAction::OpenModelPicker, client);
                }
                PaletteAction::SelectSkill => {
                    return self.handle_side_slash_command(Command::Skills, String::new(), client);
                }
                PaletteAction::OpenActivitySplit => {
                    return self.handle_side_composer_action(ComposerAction::OpenActivity, client);
                }
                PaletteAction::InterruptTurn => {
                    return self.handle_side_composer_action(ComposerAction::InterruptTurn, client);
                }
                PaletteAction::ReopenRequests => {
                    self.reopen_side_pending_request();
                    return Ok(());
                }
                PaletteAction::ResumeQueue => {
                    return self.handle_side_composer_action(ComposerAction::ResumeQueue, client);
                }
                PaletteAction::RefreshTranscript => {
                    return self.handle_side_slash_command(Command::Refresh, String::new(), client);
                }
                PaletteAction::OpenShell => {
                    if let Some(sid) = self.side_chat.selected_id.clone() {
                        client.request(HubRequest::ThreadCommand(
                            ThreadCommand::OpenCompanionShell {
                                env_id: self.env_id.clone(),
                                thread_id: sid,
                            },
                        ))?;
                    }
                    return Ok(());
                }
                PaletteAction::RenameThread => {
                    if let Some(snap) = &self.side_chat.snapshot {
                        self.modal = Some(Modal::RenameThread(RenameThreadModal::new(
                            snap.meta.env_id.clone(),
                            snap.meta.thread_id.clone(),
                            &snap.meta.title,
                        )));
                    }
                    return Ok(());
                }
                PaletteAction::ArchiveDeleteThread => {
                    if let Some(snap) = &self.side_chat.snapshot {
                        match client.request(HubRequest::CheckShellJobs {
                            env_id: snap.meta.env_id.clone(),
                            thread_id: snap.meta.thread_id.clone(),
                        }) {
                            Ok(HubResponse::ShellJobs(jobs)) => {
                                self.modal = Some(Modal::ArchiveDelete(ArchiveDeleteModal::new(
                                    snap.meta.env_id.clone(),
                                    snap.meta.thread_id.clone(),
                                    snap.meta.title.clone(),
                                    jobs,
                                )));
                            }
                            Ok(HubResponse::Error(err)) => {
                                self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                            }
                            Ok(_) => {
                                self.set_toast(
                                    "Unexpected Hub response while inspecting shell jobs.",
                                );
                            }
                            Err(err) => {
                                self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                            }
                        }
                    }
                    return Ok(());
                }
                PaletteAction::CopyLastReply => {
                    if let Some(text) = self.side_chat.snapshot.as_ref().and_then(|s| {
                        s.messages
                            .iter()
                            .rev()
                            .find(|m| m.role == "assistant" && !m.text.trim().is_empty())
                            .map(|m| m.text.clone())
                    }) {
                        self.perform_copy(&text, "side chat reply");
                    } else {
                        self.set_toast("Nothing to copy");
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        match action {
            PaletteAction::NewThread => {
                self.handle_slash_command(Command::New, String::new(), client)
            }
            PaletteAction::SwitchThread => self.open_thread_picker(client),
            PaletteAction::OpenTree => self.open_tree(client),
            PaletteAction::ToggleSidebar => {
                self.toggle_left_sidebar(SidebarToggleMode::Toggle, client)
            }
            PaletteAction::ToggleSideChat => self.toggle_side_chat(client),
            PaletteAction::NewSideChat => self.open_new_side_chat(client),
            PaletteAction::SelectModel => {
                self.side_model_picker_active = false;
                self.open_model_picker(client)
            }
            PaletteAction::SelectSkill => {
                self.handle_slash_command(Command::Skills, String::new(), client)
            }
            PaletteAction::SwitchProject => self.open_project_picker(client),
            PaletteAction::RegisterCwd => {
                self.handle_slash_command(Command::AddProject, String::new(), client)
            }
            PaletteAction::OpenShell => {
                if let Some(tid) = self.thread_id.clone() {
                    client.request(HubRequest::ThreadCommand(
                        ThreadCommand::OpenCompanionShell {
                            env_id: self.env_id.clone(),
                            thread_id: tid,
                        },
                    ))?;
                }
                Ok(())
            }
            PaletteAction::OpenActivitySplit => self.open_activity_split(client),
            PaletteAction::RenameThread => {
                if let Some(snap) = &self.snapshot {
                    self.modal = Some(Modal::RenameThread(RenameThreadModal::new(
                        snap.meta.env_id.clone(),
                        snap.meta.thread_id.clone(),
                        &snap.meta.title,
                    )));
                }
                Ok(())
            }
            PaletteAction::ArchiveDeleteThread => {
                if let Some(snap) = &self.snapshot {
                    match client.request(HubRequest::CheckShellJobs {
                        env_id: snap.meta.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                    }) {
                        Ok(HubResponse::ShellJobs(jobs)) => {
                            self.modal = Some(Modal::ArchiveDelete(ArchiveDeleteModal::new(
                                snap.meta.env_id.clone(),
                                snap.meta.thread_id.clone(),
                                snap.meta.title.clone(),
                                jobs,
                            )));
                        }
                        Ok(HubResponse::Error(err)) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                        Ok(_) => {
                            self.set_toast("Unexpected Hub response while inspecting shell jobs.");
                        }
                        Err(err) => {
                            self.set_toast(format!("Cannot inspect shell jobs: {err}"));
                        }
                    }
                }
                Ok(())
            }
            PaletteAction::CopyLastReply => {
                self.copy_last_assistant_reply();
                Ok(())
            }
            PaletteAction::NextBlocked => {
                let resp = client.request(HubRequest::SidebarAction(
                    crate::protocol::SidebarAction::NextBlocked {
                        current_thread_id: self.thread_id.clone(),
                    },
                ))?;
                if let HubResponse::NextBlockedResult {
                    env_id, thread_id, ..
                } = resp
                {
                    self.switch_thread(env_id, Some(thread_id), None, client)?;
                } else {
                    self.set_toast("No blocked threads");
                }
                Ok(())
            }
            PaletteAction::ToggleMouse => {
                self.mouse_enabled = !self.mouse_enabled;
                self.set_toast(if self.mouse_enabled {
                    "Mouse capture enabled"
                } else {
                    "Mouse capture disabled"
                });
                Ok(())
            }
            PaletteAction::RefreshTranscript => {
                self.handle_slash_command(Command::Refresh, String::new(), client)
            }
            PaletteAction::InterruptTurn => {
                self.handle_composer_action(ComposerAction::InterruptTurn, client)
            }
            PaletteAction::ReopenRequests => {
                self.reopen_pending_request();
                Ok(())
            }
            PaletteAction::ResumeQueue => {
                self.handle_composer_action(ComposerAction::ResumeQueue, client)
            }
            PaletteAction::ShowHelp => {
                self.modal = Some(Modal::Help(HelpModal::with_shortcuts(
                    self.shortcuts.labels.clone(),
                )));
                Ok(())
            }
            PaletteAction::Quit => {
                self.should_quit = true;
                Ok(())
            }
        }
    }

    fn create_thread_and_send(
        &mut self,
        prompt: String,
        options: NewThreadOptions,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(project_id) = self.project_id.clone().or_else(|| {
            self.projects
                .iter()
                .find(|p| p.env_id == self.env_id)
                .map(|p| p.id.clone())
        }) else {
            self.composer.restore_last_draft(&prompt);
            self.set_toast("No project selected. Use /project first.");
            return Ok(());
        };
        let project_root = self
            .projects
            .iter()
            .find(|p| p.env_id == self.env_id && p.id == project_id)
            .map(|p| p.workspace_root.clone())
            .unwrap_or_else(|| self.project_root.clone());

        let spec = CreateThreadSpec {
            env_id: self.env_id.clone(),
            project_id: project_id.clone(),
            project_root,
            branch: options.branch.clone(),
            workspace: options.workspace.clone(),
            model: options.model.clone(),
            runtime_mode: options.runtime_mode,
            interaction_mode: options.interaction_mode,
            prompt: prompt.clone(),
        };
        match client.request(HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec))) {
            Ok(HubResponse::CreatedThread { env_id, thread_id }) => {
                // Clear new-chat drafts for both the target project and any `None` fallback key.
                let prev_pid = self.project_id.clone();
                self.state
                    .clear_draft(WorkspaceState::draft_new_key(&env_id, Some(&project_id)));
                if prev_pid.as_deref() != Some(project_id.as_str()) {
                    self.state
                        .clear_draft(WorkspaceState::draft_new_key(&env_id, prev_pid.as_deref()));
                }
                self.parent_draft_dirty = false;
                self.project_id = Some(project_id.clone());
                self.save_project_defaults_from_composer();
                self.flush_workspace_state_toasted();
                self.composer.exit_new_thread_mode();
                self.switch_thread(env_id, Some(thread_id), Some(project_id), client)?;
            }
            Ok(HubResponse::Error(err)) => {
                self.composer.restore_last_draft(&prompt);
                self.set_toast(format!("Create thread failed (draft preserved): {err}"));
            }
            Err(err) => {
                self.composer.restore_last_draft(&prompt);
                self.set_toast(format!("Hub disconnected (draft preserved): {err}"));
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn dispatch_request_response(
        &mut self,
        request_id: &str,
        response: Response,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(tid) = self.thread_id.clone() else {
            return Ok(());
        };
        let key = (self.env_id.clone(), tid.clone());
        let resp = match client.request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: self.env_id.clone(),
            thread_id: tid.clone(),
            request_id: request_id.to_owned(),
            response: response.clone().into(),
        })) {
            Ok(resp) => resp,
            Err(err) => {
                // ADR-0003: preserve the entered response when the IPC reply is lost after submit.
                self.saved_pending_responses
                    .insert(key, (request_id.to_owned(), response));
                if let Some(req) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                    .cloned()
                {
                    self.request_card = Some(PendingRequestCard::retry(&req, err));
                    self.focus = PaneFocus::RequestCard;
                } else {
                    self.set_toast(err);
                }
                return Ok(());
            }
        };
        match resp {
            HubResponse::RequestOutcome(outcome) => match outcome {
                RequestDispatchResult::Accepted | RequestDispatchResult::AlreadyResolved => {
                    if self.saved_response(request_id).is_some() {
                        self.saved_pending_responses.remove(&key);
                    }
                    self.request_card = None;
                    if let Some(snap) = &mut self.snapshot {
                        snap.pending_requests.retain(|r| r.id() != request_id);
                    }
                    self.focus = PaneFocus::Composer;
                    self.set_toast(match outcome {
                        RequestDispatchResult::Accepted => "Response sent",
                        _ => "Request was already resolved elsewhere",
                    });
                }
                RequestDispatchResult::CheckFailed { reason }
                | RequestDispatchResult::Rejected { reason }
                | RequestDispatchResult::Unconfirmed { reason } => {
                    self.saved_pending_responses
                        .insert(key, (request_id.to_owned(), response));
                    if let Some(req) = self
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                        .cloned()
                    {
                        self.request_card = Some(PendingRequestCard::retry(&req, reason));
                        self.focus = PaneFocus::RequestCard;
                    } else {
                        self.request_card = None;
                        self.focus = PaneFocus::Composer;
                        self.set_toast(reason);
                    }
                }
            },
            HubResponse::Error(err) => {
                self.set_toast(err);
                self.request_card = None;
                self.focus = PaneFocus::Composer;
            }
            _ => {
                self.request_card = None;
                self.focus = PaneFocus::Composer;
            }
        }
        Ok(())
    }

    fn reopen_pending_request(&mut self) {
        let Some(snap) = &self.snapshot else {
            self.set_toast("No pending requests");
            return;
        };
        let request = self
            .pending_requests
            .get(&self.env_id)
            .and_then(|pending| pending.current(&snap.meta.thread_id, &snap.pending_requests))
            .or_else(|| snap.pending_requests.first());
        if let Some(req) = request {
            self.request_card = Some(self.pending_card(req));
            self.focus = PaneFocus::RequestCard;
        } else {
            self.set_toast("No pending requests");
        }
    }

    fn fetch_branches_for_current_project(&mut self, client: &mut dyn HubClient) {
        self.branches.clear();
        let pid = self.project_id.clone().or_else(|| {
            self.projects
                .iter()
                .find(|p| p.env_id == self.env_id)
                .map(|p| p.id.clone())
        });
        if let Some(project_id) = pid
            && let Ok(HubResponse::Branches(branches)) = client.request(HubRequest::ListBranches {
                env_id: self.env_id.clone(),
                project_id,
            })
        {
            self.branches = branches;
        }
    }

    fn open_worktree_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        self.fetch_branches_for_current_project(client);
        self.modal = Some(Modal::WorktreePicker(WorktreePickerModal::new(
            self.branches.clone(),
            &self.composer.new_options.workspace,
        )));
        Ok(())
    }

    fn open_branch_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        self.fetch_branches_for_current_project(client);
        self.modal = Some(Modal::WorktreePicker(WorktreePickerModal::for_branch(
            self.branches.clone(),
            self.composer.new_options.branch.as_deref(),
        )));
        Ok(())
    }

    fn open_model_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if self.models.is_empty()
            && let Ok(HubResponse::Models(models)) = client.request(HubRequest::ListModels {
                env_id: self.env_id.clone(),
            })
        {
            self.models = models;
        }
        let current = if self.composer.new_thread_mode {
            self.composer.new_options.model.as_ref()
        } else {
            self.snapshot.as_ref().and_then(|s| s.meta.model.as_ref())
        };
        self.modal = Some(Modal::ModelPicker(ModelPickerModal::new(
            self.models.clone(),
            current,
        )));
        Ok(())
    }

    fn open_project_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        self.refresh_sidebar_cache(client);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.project_root.clone());
        self.modal = Some(Modal::ProjectPicker(ProjectPickerModal::new(
            self.projects.clone(),
            self.env_id.clone(),
            cwd,
        )));
        Ok(())
    }

    pub(super) fn open_activity_split(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if let Some(tid) = self.thread_id.clone() {
            let resp = client.request(HubRequest::ThreadCommand(
                ThreadCommand::OpenActivitySplit {
                    env_id: self.env_id.clone(),
                    thread_id: tid,
                },
            ))?;
            if let HubResponse::Error(err) = resp {
                self.set_toast(err);
            }
        }
        Ok(())
    }
}
