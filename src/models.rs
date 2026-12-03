use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_keeps_provider_identity_and_excludes_unavailable_instances() {
        let entries = catalog(&json!({"providers": [
            {"instanceId": "primary", "displayName": "Primary", "enabled": true,
             "models": [{"slug": "shared", "name": "Shared"}, {"slug": "shared", "name": "Duplicate"}]},
            {"instanceId": "other", "models": [{"slug": "shared", "name": "Shared"}]},
            {"instanceId": "disabled", "enabled": false, "models": [{"slug": "hidden"}]},
            {"instanceId": "unavailable", "availability": "unavailable", "models": [{"slug": "hidden"}]}
        ]}));
        assert_eq!(
            entries
                .iter()
                .map(ModelChoice::qualified_name)
                .collect::<Vec<_>>(),
            ["primary/shared", "other/shared",]
        );
    }

    #[test]
    fn context_follows_active_provider_and_ignores_older_usage_and_queued_placeholders() {
        let mut tracker = ContextTracker::default();
        let usage = |used_tokens| ContextUsage {
            used_tokens,
            max_tokens: Some(200_000),
        };
        let event =
            |kind, payload| json!({"kind":"event", "event":{"type":kind, "payload":payload}});
        assert_eq!(tracker.observe(&json!({
            "kind": "snapshot",
            "projection": {
                "thread": {"id":"chat", "activeProviderThreadId":"current"},
                "providerThreads": [{"id":"current", "updatedAt":"2026-12-02T10:00:00Z",
                    "contextUsage":{"usedTokens":1000,"maxTokens":200000}}],
                "providerTurns": [{"providerThreadId":"retired",
                    "tokenUsage":{"usedTokens":180000,"maxTokens":200000,"updatedAt":"2026-12-02T10:02:00Z"}}]
            }
        })), Some(Some(usage(1000))));
        assert_eq!(tracker.observe(&event("provider-turn.updated", json!({"providerThreadId":"current",
            "tokenUsage":{"usedTokens":23000,"maxTokens":200000,"updatedAt":"2026-12-02T10:03:00Z"}}))),Some(Some(usage(23000))));
        assert_eq!(
            tracker.observe(&event(
                "provider-turn.updated",
                json!({"providerThreadId":"current",
            "tokenUsage":{"usedTokens":9000,"maxTokens":200000,"updatedAt":"2026-12-02T10:01:00Z"}})
            )),
            Some(Some(usage(23000)))
        );
        assert_eq!(
            tracker.observe(&event(
                "provider-thread.updated",
                json!({
                    "id":"queued","appThreadId":"chat","status":"not_loaded"
                })
            )),
            Some(Some(usage(23000)))
        );
        assert_eq!(
            tracker.observe(&event(
                "provider-thread.updated",
                json!({
                    "id":"next","appThreadId":"chat","status":"ready"
                })
            )),
            Some(None)
        );
        assert_eq!(usage(23000).label(), "Context 11% · 23.0k/200.0k tokens");
    }
}
