//! Model catalog parsing, provider option extraction, and context-window usage tracking.
//!
//! Parses T3 Code's `server.getConfig` payload into both legacy [`ModelChoice`] entries
//! and rich [`ModelCatalogEntry`] records (including per-model options such as reasoning
//! effort), while [`ContextTracker`] follows the active provider thread's token usage.

use crate::protocol::{ModelCatalogEntry, ModelOptionDef, ModelSelection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub instance_id: String,
    pub provider_name: String,
    pub slug: String,
    pub name: String,
}

impl ModelChoice {
    pub fn qualified_name(&self) -> String {
        format!("{}/{}", self.instance_id, self.slug)
    }
}

pub fn catalog(config: &Value) -> Vec<ModelChoice> {
    let mut choices = Vec::new();
    for provider in config["providers"].as_array().into_iter().flatten() {
        if provider["enabled"] == false || provider["availability"] == "unavailable" {
            continue;
        }
        let Some(instance_id) = provider["instanceId"].as_str() else {
            continue;
        };
        let provider_name = provider["displayName"].as_str().unwrap_or(instance_id);
        for model in provider["models"].as_array().into_iter().flatten() {
            let Some(slug) = model["slug"].as_str() else {
                continue;
            };
            if !choices.iter().any(|choice: &ModelChoice| {
                choice.instance_id == instance_id && choice.slug == slug
            }) {
                choices.push(ModelChoice {
                    instance_id: instance_id.to_owned(),
                    provider_name: crate::one_line(provider_name),
                    slug: slug.to_owned(),
                    name: crate::one_line(model["name"].as_str().unwrap_or(slug)),
                });
            }
        }
    }
    choices
}

/// Parses provider models and their configurable options (such as reasoning effort)
/// into `ModelCatalogEntry` items while preserving provider identity and availability filtering.
pub fn catalog_entries(config: &Value) -> Vec<ModelCatalogEntry> {
    let mut entries = Vec::new();
    for provider in config["providers"].as_array().into_iter().flatten() {
        if provider["enabled"] == false || provider["availability"] == "unavailable" {
            continue;
        }
        let Some(instance_id) = provider["instanceId"].as_str() else {
            continue;
        };
        let provider_name =
            crate::one_line(provider["displayName"].as_str().unwrap_or(instance_id));
        for model in provider["models"].as_array().into_iter().flatten() {
            let Some(slug) = model["slug"].as_str() else {
                continue;
            };
            if entries.iter().any(|entry: &ModelCatalogEntry| {
                entry.instance_id == instance_id && entry.slug == slug
            }) {
                continue;
            }
            let display_name = crate::one_line(model["name"].as_str().unwrap_or(slug));
            let options = parse_model_options(model);
            entries.push(ModelCatalogEntry {
                instance_id: instance_id.to_owned(),
                provider_name: provider_name.clone(),
                slug: slug.to_owned(),
                display_name,
                options,
            });
        }
    }
    entries
}

fn parse_model_options(model: &Value) -> Vec<ModelOptionDef> {
    let mut options = Vec::new();
    if let Some(raw_opts) = model["options"].as_array() {
        for opt in raw_opts {
            let Some(id) = opt["id"].as_str() else {
                continue;
            };
            let values: Vec<String> = opt["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            if values.is_empty() {
                continue;
            }
            let label = crate::one_line(opt["label"].as_str().unwrap_or(id));
            let default = opt["default"].as_str().map(str::to_owned);
            options.push(ModelOptionDef {
                id: id.to_owned(),
                label,
                values,
                default,
            });
        }
    }
    if options.is_empty()
        && let Some(levels) = model["capabilities"]["reasoningEffortLevels"]
            .as_array()
            .or_else(|| model["reasoningEffortLevels"].as_array())
    {
        let values: Vec<String> = levels
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .or_else(|| v["value"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        if !values.is_empty() {
            let default = model["capabilities"]["defaultReasoningEffort"]
                .as_str()
                .or_else(|| model["defaultReasoningEffort"].as_str())
                .map(str::to_owned)
                .or_else(|| values.first().cloned());
            options.push(ModelOptionDef {
                id: "reasoningEffort".into(),
                label: "Reasoning".into(),
                values,
                default,
            });
        }
    }
    options
}

/// Builds a `ModelSelection` populated with each option's default (or first) value.
pub fn default_selection(entry: &ModelCatalogEntry) -> ModelSelection {
    let mut options = BTreeMap::new();
    for opt in &entry.options {
        if let Some(val) = opt.default.clone().or_else(|| opt.values.first().cloned()) {
            options.insert(opt.id.clone(), val);
        }
    }
    ModelSelection {
        instance_id: entry.instance_id.clone(),
        model: entry.slug.clone(),
        options,
    }
}

/// Formats a compact human-readable label for a `ModelSelection`, including option values.
pub fn format_model_selection(selection: &ModelSelection, catalog: &[ModelCatalogEntry]) -> String {
    let base = catalog
        .iter()
        .find(|entry| entry.instance_id == selection.instance_id && entry.slug == selection.model)
        .map(|entry| entry.display_name.as_str())
        .unwrap_or(selection.model.as_str());
    if selection.options.is_empty() {
        return base.to_owned();
    }
    let opts: Vec<&str> = selection.options.values().map(String::as_str).collect();
    format!("{base} ({})", opts.join(", "))
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub max_tokens: Option<u64>,
}

impl ContextUsage {
    pub fn label(self) -> String {
        match self.max_tokens.filter(|max| *max > 0) {
            Some(max) => {
                let percent = ((self.used_tokens as u128 * 100) / max as u128).min(100);
                format!(
                    "Context {percent}% · {}/{} tokens",
                    compact(self.used_tokens),
                    compact(max)
                )
            }
            None => format!("Context {} tokens", compact(self.used_tokens)),
        }
    }
}

fn compact(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    }
}

#[derive(Default)]
pub struct ContextTracker {
    app_thread: Option<String>,
    active_provider_thread: Option<String>,
    reports: HashMap<String, Report>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    #[serde(flatten)]
    usage: ContextUsage,
    updated_at: Option<String>,
}

impl ContextTracker {
    pub fn observe(&mut self, item: &Value) -> Option<Option<ContextUsage>> {
        match item["kind"].as_str()? {
            "snapshot" => {
                let projection = &item["projection"];
                self.reports.clear();
                self.app_thread = projection["thread"]["id"].as_str().map(str::to_owned);
                self.read_thread(&projection["thread"]);
                for thread in projection["providerThreads"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    self.read_report(&thread["id"], &thread["contextUsage"], &thread["updatedAt"]);
                }
                for turn in projection["providerTurns"].as_array().into_iter().flatten() {
                    self.read_report(
                        &turn["providerThreadId"],
                        &turn["tokenUsage"],
                        &turn["updatedAt"],
                    );
                }
            }
            "event" => {
                let event = &item["event"];
                let payload = &event["payload"];
                match event["type"].as_str()? {
                    "provider-thread.updated" => {
                        // A queued provider thread is a placeholder until it owns the conversation.
                        let queued_placeholder = payload["status"] == "not_loaded"
                            && payload["firstRunOrdinal"].is_null()
                            && payload["nativeThreadRef"].is_null()
                            && payload["providerSessionId"].is_null();
                        if !queued_placeholder
                            && self
                                .app_thread
                                .as_deref()
                                .is_some_and(|id| payload["appThreadId"] == id)
                        {
                            self.active_provider_thread = payload["id"].as_str().map(str::to_owned);
                        }
                        self.read_report(
                            &payload["id"],
                            &payload["contextUsage"],
                            &payload["updatedAt"],
                        );
                    }
                    "provider-turn.updated" => self.read_report(
                        &payload["providerThreadId"],
                        &payload["tokenUsage"],
                        &payload["updatedAt"],
                    ),
                    kind if kind.starts_with("thread.")
                        && payload.get("activeProviderThreadId").is_some() =>
                    {
                        self.read_thread(payload)
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(
            self.active_provider_thread
                .as_ref()
                .and_then(|id| self.reports.get(id))
                .map(|report| report.usage),
        )
    }

    fn read_thread(&mut self, thread: &Value) {
        self.active_provider_thread = thread["activeProviderThreadId"].as_str().map(str::to_owned);
    }

    fn read_report(&mut self, id: &Value, value: &Value, timestamp: &Value) {
        let Some(id) = id.as_str() else { return };
        let Ok(mut report) = serde_json::from_value::<Report>(value.clone()) else {
            return;
        };
        if report.updated_at.is_none() {
            report.updated_at = timestamp.as_str().map(str::to_owned);
        }
        if self
            .reports
            .get(id)
            .is_none_or(|old| report.updated_at >= old.updated_at)
        {
            self.reports.insert(id.to_owned(), report);
        }
    }
}
