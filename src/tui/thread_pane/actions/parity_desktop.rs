//! Desktop parity slash-command handlers (`/git`, `/browser open`, `/settings`, `/theme`) (L5, ADR-0016).

use super::super::ThreadPane;
use super::parity_parse::split_shell_tokens;
use crate::env::local_cli::LocalCliOperation;
use crate::env::local_cli::desktop::{
    DesktopGitDiffScope, DesktopGitQuery, DesktopOperation, sanitize_bounded_line,
    validate_git_relative_path,
};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::tui::modals::{
    DesktopToolKind, DesktopToolsAction, DesktopToolsModal, GitViewTab, Modal,
};
use std::time::Instant;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::tui::thread_pane) struct GitDiffOptions {
    pub scope: DesktopGitDiffScope,
    pub path: Option<String>,
    pub stat_only: bool,
}

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_git_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        let tokens = match split_shell_tokens(argument) {
            Ok(toks) => toks,
            Err(err) => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::Git(GitViewTab::Branches),
                    caps,
                    err,
                )));
                return Ok(());
            }
        };
        let mut diff_opts = GitDiffOptions::default();
        let tab = match tokens.first().map(String::as_str) {
            None | Some("branches") => GitViewTab::Branches,
            Some("status") => GitViewTab::Status,
            Some("diff") => {
                for tok in tokens.iter().skip(1) {
                    match tok.as_str() {
                        "staged" | "--staged" => diff_opts.scope = DesktopGitDiffScope::Staged,
                        "head" | "HEAD" => diff_opts.scope = DesktopGitDiffScope::Head,
                        "--stat" => diff_opts.stat_only = true,
                        other => {
                            if diff_opts.path.is_some() {
                                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                                    env_id,
                                    project_id,
                                    DesktopToolKind::Git(GitViewTab::Diff),
                                    caps,
                                    "Expected at most one relative path for `/git diff`.",
                                )));
                                return Ok(());
                            }
                            if let Err(err) = validate_git_relative_path(other) {
                                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                                    env_id,
                                    project_id,
                                    DesktopToolKind::Git(GitViewTab::Diff),
                                    caps,
                                    err.to_string(),
                                )));
                                return Ok(());
                            }
                            diff_opts.path = Some(other.to_owned());
                        }
                    }
                }
                GitViewTab::Diff
            }
            Some(other) => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::Git(GitViewTab::Branches),
                    caps,
                    format!(
                        "Unknown /git subcommand `{}`. Expected branches, status, or diff.",
                        sanitize_bounded_line(other, 64, None)
                    ),
                )));
                return Ok(());
            }
        };
        if tab == GitViewTab::Diff {
            self.last_git_diff = diff_opts.clone();
        }
        self.modal = Some(Modal::DesktopTools(DesktopToolsModal::loading(
            env_id,
            project_id,
            DesktopToolKind::Git(tab),
            caps,
            "Loading git view...",
        )));
        self.load_git_tab(tab, diff_opts, client);
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn handle_browser_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        let tokens = match split_shell_tokens(argument) {
            Ok(t) => t,
            Err(err) => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::BrowserOpen,
                    caps,
                    err,
                )));
                return Ok(());
            }
        };
        match tokens.as_slice() {
            [sub, ..] if sub == "setup" => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::BrowserOpen,
                    caps,
                    DesktopOperation::reject_browser_setup().to_string(),
                )));
            }
            [sub, url] if sub == "open" => {
                if env_id != "local" {
                    self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                        env_id.clone(),
                        project_id,
                        DesktopToolKind::BrowserOpen,
                        caps,
                        format!(
                            "Browser open is local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                        ),
                    )));
                    return Ok(());
                }
                match DesktopOperation::parse_browser_open(url) {
                    Ok(op) => {
                        if let Some(confirm) = op.confirmation() {
                            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::confirm(
                                env_id,
                                project_id,
                                DesktopToolKind::BrowserOpen,
                                caps,
                                op,
                                confirm,
                            )));
                        }
                    }
                    Err(err) => {
                        self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                            env_id,
                            project_id,
                            DesktopToolKind::BrowserOpen,
                            caps,
                            err.to_string(),
                        )));
                    }
                }
            }
            _ => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::BrowserOpen,
                    caps,
                    "Usage: /browser open <http(s)://url>",
                )));
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn handle_settings_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        if !argument.trim().is_empty() {
            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                env_id,
                project_id,
                DesktopToolKind::Settings,
                caps,
                DesktopOperation::reject_settings_mutation().to_string(),
            )));
            return Ok(());
        }
        if env_id != "local" {
            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                env_id.clone(),
                project_id,
                DesktopToolKind::Settings,
                caps,
                format!(
                    "Settings/status inspection is local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                ),
            )));
            return Ok(());
        }
        let label = "Loading t3 status --json...";
        self.modal = Some(Modal::DesktopTools(DesktopToolsModal::loading(
            env_id.clone(),
            project_id.clone(),
            DesktopToolKind::Settings,
            caps,
            label,
        )));
        self.submit_tracked_local_cli_job(
            &env_id,
            LocalCliOperation::Desktop {
                project_id,
                operation: Box::new(DesktopOperation::Status),
            },
            false,
            label,
            client,
        );
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn handle_theme_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        if env_id != "local" {
            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                env_id.clone(),
                project_id,
                DesktopToolKind::Theme,
                caps,
                format!(
                    "Theme commands are local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                ),
            )));
            return Ok(());
        }
        let op = match DesktopOperation::parse_theme_cli_args(argument) {
            Ok(op) => op,
            Err(err) => {
                self.modal = Some(Modal::DesktopTools(DesktopToolsModal::error(
                    env_id,
                    project_id,
                    DesktopToolKind::Theme,
                    caps,
                    err.to_string(),
                )));
                return Ok(());
            }
        };
        if let Some(confirm) = op.confirmation() {
            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::confirm(
                env_id,
                project_id,
                DesktopToolKind::Theme,
                caps,
                op,
                confirm,
            )));
        } else {
            let label = "Loading current theme...";
            self.modal = Some(Modal::DesktopTools(DesktopToolsModal::loading(
                env_id.clone(),
                project_id.clone(),
                DesktopToolKind::Theme,
                caps,
                label,
            )));
            self.submit_tracked_local_cli_job(
                &env_id,
                LocalCliOperation::Desktop {
                    project_id,
                    operation: Box::new(op),
                },
                false,
                label,
                client,
            );
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn apply_desktop_tools_action(
        &mut self,
        action: DesktopToolsAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        match action {
            DesktopToolsAction::CancelPending => {
                self.detach_or_clear_active_job();
                self.modal = None;
                self.set_toast("Desktop action cancelled");
            }
            DesktopToolsAction::SwitchGitTab(tab) => {
                let diff_opts = self.last_git_diff.clone();
                self.load_git_tab(tab, diff_opts, client);
            }
            DesktopToolsAction::Refresh => {
                let kind = match self.modal.as_ref() {
                    Some(Modal::DesktopTools(m)) => m.kind(),
                    _ => return Ok(()),
                };
                match kind {
                    DesktopToolKind::Git(tab) => {
                        let diff_opts = self.last_git_diff.clone();
                        self.load_git_tab(tab, diff_opts, client);
                    }
                    DesktopToolKind::Settings => {
                        self.submit_tracked_local_cli_job(
                            &env_id,
                            LocalCliOperation::Desktop {
                                project_id,
                                operation: Box::new(DesktopOperation::Status),
                            },
                            false,
                            "Refreshing t3 status --json...",
                            client,
                        );
                    }
                    DesktopToolKind::Theme => {
                        self.submit_tracked_local_cli_job(
                            &env_id,
                            LocalCliOperation::Desktop {
                                project_id,
                                operation: Box::new(DesktopOperation::ThemeShow),
                            },
                            false,
                            "Refreshing current theme...",
                            client,
                        );
                    }
                    DesktopToolKind::BrowserOpen => {}
                }
            }
            DesktopToolsAction::ConfirmOperation(op) => {
                if env_id != "local" {
                    if let Some(Modal::DesktopTools(modal)) = self.modal.as_mut() {
                        modal.set_error(
                            format!(
                                "Desktop action disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                            ),
                            false,
                            false,
                        );
                    }
                    return Ok(());
                }
                if let Err(err) = op.validate() {
                    if let Some(Modal::DesktopTools(modal)) = self.modal.as_mut() {
                        modal.set_error(err.to_string(), false, false);
                    }
                    return Ok(());
                }
                let label = format!("Running {}...", op.label());
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Desktop {
                        project_id,
                        operation: Box::new(op),
                    },
                    true,
                    &label,
                    client,
                );
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn load_git_tab(
        &mut self,
        tab: GitViewTab,
        diff_opts: GitDiffOptions,
        client: &mut dyn HubClient,
    ) {
        let env_id = self.env_id.clone();
        let project_id = self.project_id.clone();
        match tab {
            GitViewTab::Branches => {
                self.detach_or_clear_active_job();
                let Some(pid) = project_id.or_else(|| {
                    self.projects
                        .iter()
                        .find(|p| p.env_id == env_id)
                        .map(|p| p.id.clone())
                }) else {
                    if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                        m.set_error("Open or select a project first (/project).", false, false);
                    }
                    return;
                };
                match client.request(HubRequest::ListBranches {
                    env_id: env_id.clone(),
                    project_id: pid,
                }) {
                    Ok(HubResponse::Branches(branches)) => {
                        let mut lines = Vec::new();
                        if branches.is_empty() {
                            lines.push("No branches returned.".into());
                        } else {
                            for b in branches {
                                let mut tags = Vec::new();
                                if b.is_default {
                                    tags.push("default");
                                }
                                if b.is_remote {
                                    tags.push("remote");
                                }
                                let suffix = if tags.is_empty() {
                                    String::new()
                                } else {
                                    format!(" [{}]", tags.join(", "))
                                };
                                lines.push(format!(
                                    "{}{suffix}",
                                    sanitize_bounded_line(&b.name, 256, None)
                                ));
                            }
                        }
                        if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                            m.set_lines(lines, false, true);
                        }
                    }
                    Ok(HubResponse::Error(err)) => {
                        if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                            m.set_error(err, false, true);
                        }
                    }
                    Ok(_) => {
                        if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                            m.set_error(
                                "Unexpected Hub response while listing branches.",
                                false,
                                true,
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                            m.set_error(format!("Hub disconnected: {err}"), false, true);
                        }
                    }
                }
            }
            GitViewTab::Status | GitViewTab::Diff => {
                let kind_name = if tab == GitViewTab::Status {
                    "git status"
                } else {
                    match diff_opts.scope {
                        DesktopGitDiffScope::WorkingTree => "git diff",
                        DesktopGitDiffScope::Staged => "git diff --staged",
                        DesktopGitDiffScope::Head => "git diff HEAD",
                    }
                };
                if env_id != "local" {
                    let msg = format!(
                        "Read-only `{kind_name}` is disabled for remote Environment `{env_id}` (only `branches` via RPC; zero local CLI fallback)."
                    );
                    if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                        m.set_error(msg, false, false);
                    }
                    return;
                }
                let Some(pid) = project_id.or_else(|| {
                    self.projects
                        .iter()
                        .find(|p| p.env_id == env_id)
                        .map(|p| p.id.clone())
                }) else {
                    if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                        m.set_error("Open or select a project first (/project).", false, false);
                    }
                    return;
                };
                let query = match tab {
                    GitViewTab::Status => DesktopGitQuery::Status { project_id: pid },
                    GitViewTab::Diff => DesktopGitQuery::Diff {
                        project_id: pid,
                        scope: diff_opts.scope,
                        path: diff_opts.path,
                        stat_only: diff_opts.stat_only,
                    },
                    GitViewTab::Branches => unreachable!(),
                };
                if let Err(err) = query.validate() {
                    if let Some(Modal::DesktopTools(m)) = self.modal.as_mut() {
                        m.set_error(err.to_string(), false, false);
                    }
                    return;
                }
                let label = format!("Loading {kind_name}...");
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Git(Box::new(query)),
                    false,
                    &label,
                    client,
                );
            }
        }
    }
}
