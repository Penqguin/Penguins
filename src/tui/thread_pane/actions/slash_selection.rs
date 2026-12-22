//! Direct argument selection for `/model <provider/model>` and `/thread <number>`
//! routed through the existing picker modals and `apply_modal_result`.

use super::super::{ThreadPane, ThreadPickerIdentity};
use crate::models::format_model_selection;
use crate::protocol::{
    HubClient, HubRequest, HubResponse, ModelCatalogEntry, ModelSelection, SidebarThreadNode,
    ThreadCommand,
};
use crate::tui::modals::{
    ModalOutcome, ModalResult, ModelPickerModal, ThreadPickerItem, ThreadPickerModal,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_model_command(
        &mut self,
        argument: &str,
        for_side: bool,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let target = argument.trim();
        if target.is_empty() {
            return if for_side {
                self.open_side_model_picker(client)
            } else {
                self.side_model_picker_active = false;
                self.open_model_picker(client)
            };
        }
        if let Err(msg) = validate_model_target(target) {
            self.set_toast(msg);
            return Ok(());
        }
        let mut refreshed = false;
        if self.models.is_empty() {
            if !self.refresh_models_catalog(client) {
                return Ok(());
            }
            refreshed = true;
            if self.models.is_empty() {
                self.set_toast(format!("No models available to select '{target}'"));
                return Ok(());
            }
        }
        let entry = match resolve_model_entry(&self.models, target) {
            Ok(entry) => entry.clone(),
            Err(ModelLookupError::Unknown(_)) if !refreshed => {
                if !self.refresh_models_catalog(client) {
                    return Ok(());
                }
                if self.models.is_empty() {
                    self.set_toast(format!("No models available to select '{target}'"));
                    return Ok(());
                }
                match resolve_model_entry(&self.models, target) {
                    Ok(entry) => entry.clone(),
                    Err(err) => {
                        self.set_toast(err.into_message());
                        return Ok(());
                    }
                }
            }
            Err(err) => {
                self.set_toast(err.into_message());
                return Ok(());
            }
        };
        let can_apply = if for_side {
            self.side_chat.new_mode || self.side_chat.selected_id.is_some()
        } else {
            self.composer.new_thread_mode || self.thread_id.is_some()
        };
        if !can_apply {
            self.set_toast(if for_side {
                "No Side chat selected to change model."
            } else {
                "No thread selected to change model."
            });
            return Ok(());
        }
        let current = if for_side {
            if self.side_chat.new_mode {
                self.side_chat.composer.new_options.model.as_ref()
            } else {
                self.side_chat
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.meta.model.as_ref())
            }
        } else if self.composer.new_thread_mode {
            self.composer.new_options.model.as_ref()
        } else {
            self.snapshot.as_ref().and_then(|s| s.meta.model.as_ref())
        };
        let Some(ModalResult::Model(selection)) = selection_via_model_picker(entry, current) else {
            self.set_toast(format!("Unable to select model '{target}'"));
            return Ok(());
        };
        let label = format_model_selection(&selection, &self.models);
        self.side_model_picker_active = for_side;
        if self.apply_model_selection_result(selection, client)? {
            self.set_toast(format!("Model set to {label}"));
        }
        Ok(())
    }

    pub(super) fn apply_model_selection_result(
        &mut self,
        selection: ModelSelection,
        client: &mut dyn HubClient,
    ) -> Result<bool, String> {
        if self.side_model_picker_active {
            self.side_model_picker_active = false;
            if self.side_chat.new_mode {
                self.side_chat.composer.new_options.model = Some(selection);
                Ok(true)
            } else if let Some(sid) = self.side_chat.selected_id.clone() {
                self.send_set_model(sid, selection, client)
            } else {
                Ok(false)
            }
        } else if self.composer.new_thread_mode {
            self.composer.new_options.model = Some(selection);
            self.save_project_defaults_from_composer();
            Ok(true)
        } else if let Some(tid) = self.thread_id.clone() {
            self.send_set_model(tid, selection, client)
        } else {
            Ok(false)
        }
    }

    fn send_set_model(
        &mut self,
        thread_id: String,
        model: ModelSelection,
        client: &mut dyn HubClient,
    ) -> Result<bool, String> {
        match client.request(HubRequest::ThreadCommand(ThreadCommand::SetModel {
            env_id: self.env_id.clone(),
            thread_id,
            model,
        }))? {
            HubResponse::Error(err) => {
                self.set_toast(err);
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    fn refresh_models_catalog(&mut self, client: &mut dyn HubClient) -> bool {
        match client.request(HubRequest::ListModels {
            env_id: self.env_id.clone(),
        }) {
            Ok(HubResponse::Models(models)) => {
                self.models = models;
                true
            }
            Ok(HubResponse::Error(err)) => {
                self.set_toast(format!("Failed to load models: {err}"));
                false
            }
            Ok(_) => {
                self.set_toast("Failed to load models: unexpected Hub response.");
                false
            }
            Err(err) => {
                self.set_toast(format!("Failed to load models: {err}"));
                false
            }
        }
    }

    pub(in crate::tui::thread_pane) fn record_thread_picker_numbers(
        &mut self,
        items: &[ThreadPickerItem],
    ) {
        self.thread_picker_numbers = items.iter().map(ThreadPickerIdentity::from_item).collect();
    }

    pub(super) fn handle_thread_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let arg = argument.trim();
        if arg.is_empty() {
            return self.open_thread_picker(client);
        }
        let number = match parse_thread_number(arg) {
            Ok(n) => n,
            Err(msg) => {
                self.set_toast(msg);
                return Ok(());
            }
        };
        self.refresh_sidebar_cache(client);
        let mut items = Vec::new();
        for proj in &self.projects {
            collect_thread_picker_items(&proj.threads, &proj.title, &mut items);
        }
        if items.is_empty() {
            self.set_toast("No threads available (use /threads to browse)");
            return Ok(());
        }
        if self.thread_picker_numbers.is_empty() {
            self.record_thread_picker_numbers(&items);
        }
        if number > self.thread_picker_numbers.len() {
            self.set_toast(format!(
                "Thread {number} not found (available: 1-{})",
                self.thread_picker_numbers.len()
            ));
            return Ok(());
        }
        let target = &self.thread_picker_numbers[number - 1];
        let Some(matched) = items.into_iter().find(|item| target.matches(item)) else {
            self.set_toast(format!(
                "Thread {number} is no longer available (use /threads to refresh)"
            ));
            return Ok(());
        };
        let Some(result) = selection_via_thread_picker(vec![matched], 0) else {
            self.set_toast(format!("Unable to open thread {number}"));
            return Ok(());
        };
        self.apply_modal_result(result, client)
    }
}

enum ModelLookupError {
    Invalid(String),
    Unknown(String),
    Ambiguous(String),
}

impl ModelLookupError {
    fn into_message(self) -> String {
        match self {
            Self::Invalid(msg) | Self::Unknown(msg) | Self::Ambiguous(msg) => msg,
        }
    }
}

fn validate_model_target(target: &str) -> Result<(), String> {
    let Some((provider, model)) = target.split_once('/') else {
        return Err(format!(
            "Invalid model '{target}' (expected provider/model; use /model to browse)"
        ));
    };
    if provider.is_empty() || model.is_empty() || target.chars().any(char::is_whitespace) {
        return Err(format!(
            "Invalid model '{target}' (expected provider/model; use /model to browse)"
        ));
    }
    Ok(())
}

fn resolve_model_entry<'a>(
    models: &'a [ModelCatalogEntry],
    target: &str,
) -> Result<&'a ModelCatalogEntry, ModelLookupError> {
    if let Err(msg) = validate_model_target(target) {
        return Err(ModelLookupError::Invalid(msg));
    }
    let exact: Vec<&ModelCatalogEntry> = models
        .iter()
        .filter(|entry| entry.qualified_name() == target)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        let names = exact
            .iter()
            .map(|e| e.qualified_name())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ModelLookupError::Ambiguous(format!(
            "Ambiguous model '{target}': matches {names}"
        )));
    }
    let fold: Vec<&ModelCatalogEntry> = models
        .iter()
        .filter(|entry| entry.qualified_name().eq_ignore_ascii_case(target))
        .collect();
    match fold.as_slice() {
        [only] => Ok(*only),
        [] => Err(ModelLookupError::Unknown(format!(
            "Unknown model '{target}' (use /model to browse)"
        ))),
        many => {
            let names = many
                .iter()
                .map(|e| e.qualified_name())
                .collect::<Vec<_>>()
                .join(", ");
            Err(ModelLookupError::Ambiguous(format!(
                "Ambiguous model '{target}': matches {names}"
            )))
        }
    }
}

fn selection_via_model_picker(
    entry: ModelCatalogEntry,
    current: Option<&ModelSelection>,
) -> Option<ModalResult> {
    let mut picker = ModelPickerModal::new(vec![entry], current);
    match picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        ModalOutcome::Submit(result) => Some(result),
        _ => None,
    }
}

fn parse_thread_number(arg: &str) -> Result<usize, String> {
    if !arg.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Invalid thread number '{arg}' (usage: /thread <number>)"
        ));
    }
    let number = arg
        .parse::<usize>()
        .map_err(|_| format!("Invalid thread number '{arg}' (usage: /thread <number>)"))?;
    if number == 0 {
        return Err(format!(
            "Invalid thread number '{arg}' (must be 1 or greater)"
        ));
    }
    Ok(number)
}

fn collect_thread_picker_items(
    nodes: &[SidebarThreadNode],
    project_title: &str,
    out: &mut Vec<ThreadPickerItem>,
) {
    for node in nodes {
        let is_side_chat = node.meta.is_side_chat();
        let parent_thread_id = node.meta.effective_parent_id().map(str::to_owned);
        out.push(ThreadPickerItem {
            env_id: node.meta.env_id.clone(),
            thread_id: node.meta.thread_id.clone(),
            project_id: node.meta.project_id.clone(),
            project_title: project_title.to_owned(),
            title: node.meta.title.clone(),
            status: node.meta.status.clone(),
            attention: node.attention.state,
            branch: node.meta.branch.clone(),
            parent_thread_id,
            is_side_chat,
        });
        collect_thread_picker_items(&node.children, project_title, out);
    }
}

fn selection_via_thread_picker(items: Vec<ThreadPickerItem>, index: usize) -> Option<ModalResult> {
    let mut picker = ThreadPickerModal::new(items, None);
    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    for _ in 0..index {
        let _ = picker.handle_key(down);
    }
    match picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        ModalOutcome::Submit(result) => Some(result),
        _ => None,
    }
}
