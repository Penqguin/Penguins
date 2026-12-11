use penguins::models::{ContextTracker, ContextUsage, ModelChoice, catalog};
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
    let event = |kind, payload| json!({"kind":"event", "event":{"type":kind, "payload":payload}});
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
    assert_eq!(
        tracker.observe(&event(
            "provider-turn.updated",
            json!({"providerThreadId":"current",
        "tokenUsage":{"usedTokens":23000,"maxTokens":200000,"updatedAt":"2026-12-02T10:03:00Z"}})
        )),
        Some(Some(usage(23000)))
    );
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
