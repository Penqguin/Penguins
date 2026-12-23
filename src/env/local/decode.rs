use super::super::{
    EnvironmentError, ProjectRecord, ReconcileShellSnapshot, ShellSnapshot, ThreadShellRecord,
};
use crate::models::ContextUsage;
use crate::one_line;
use crate::protocol::*;
use crate::requests::Requests;
use crate::skills::Skill;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn command_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let value =
        time ^ ((std::process::id() as u128) << 64) ^ NEXT.fetch_add(1, Ordering::Relaxed) as u128;
    let mut hex = format!("{value:032x}").into_bytes();
    hex[12] = b'4';
    hex[16] = b'8';
    let s = String::from_utf8(hex).unwrap_or_default();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

/// Deterministically derives a distinct UUIDv4-shaped ID from `base` so a single caller-provided
/// operation ID maps cleanly to distinct `commandId` and `targetThreadId` values across retries.
pub(super) fn derive_uuid_variant(base: &str) -> String {
    let trimmed = base.trim();
    if let Some(last) = trimmed.as_bytes().last().copied() {
        let flipped = match last {
            b'0'..=b'8' => last + 1,
            b'9' => b'a',
            b'a'..=b'e' => last + 1,
            b'f' => b'0',
            b'A'..=b'E' => last + 1,
            b'F' => b'0',
            _ => return format!("{trimmed}-derived"),
        };
        let mut bytes = trimmed.as_bytes().to_vec();
        if let Some(slot) = bytes.last_mut() {
            *slot = flipped;
        }
        if let Ok(out) = String::from_utf8(bytes) {
            return out;
        }
    }
    command_id()
}

pub(super) fn timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let days = (now.as_secs() / 86_400) as i64;
    let seconds = (now.as_secs() % 86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60,
        now.subsec_millis()
    )
}

pub(super) fn rpc_value(value: &Value) -> Value {
    value.get("value").cloned().unwrap_or_else(|| value.clone())
}

/// Classifies an Effect RPC `Exit` payload per ADR-0003:
/// - `Success` / `Done` -> `Ok(())`
/// - `Failure` with `Interrupt` cause -> `EnvironmentError::Unconfirmed`
/// - `Failure` with `Fail` / `Rejected` / `Error` -> `EnvironmentError::Rejected`
/// - Anything ambiguous -> `EnvironmentError::Unconfirmed`
pub(super) fn classify_rpc_exit(exit: &Value) -> Result<(), EnvironmentError> {
    match exit["_tag"].as_str() {
        Some("Success" | "Done") => Ok(()),
        Some("Failure") => {
            if let Some(causes) = exit["cause"].as_array() {
                if causes.iter().any(|c| c["_tag"] == "Interrupt") {
                    return Err(EnvironmentError::Unconfirmed(
                        "T3 interrupted the request before confirmation.".into(),
                    ));
                }
                if let Some(reason) = causes.iter().find_map(|c| {
                    c["error"]["message"]
                        .as_str()
                        .or_else(|| c["defect"]["message"].as_str())
                        .or_else(|| c["message"].as_str())
                }) {
                    return Err(EnvironmentError::Rejected(reason.to_owned()));
                }
            }
            if let Some(reason) = exit["message"].as_str() {
                return Err(EnvironmentError::Rejected(reason.to_owned()));
            }
            Err(EnvironmentError::Unconfirmed(
                "T3 did not confirm the command. Check the thread before retrying.".into(),
            ))
        }
        Some("Rejected" | "Error") => Err(EnvironmentError::Rejected(
            exit["message"]
                .as_str()
                .unwrap_or("T3 rejected the command.")
                .into(),
        )),
        _ if exit["success"] == true || exit["status"] == "success" => Ok(()),
        _ if exit["success"] == false => Err(EnvironmentError::Rejected(
            exit["message"]
                .as_str()
                .unwrap_or("T3 rejected the command.")
                .into(),
        )),
        _ => Err(EnvironmentError::Unconfirmed(
            "T3 did not confirm the command. Check the thread before retrying.".into(),
        )),
    }
}

fn is_valid_id(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub(super) fn value_to_project(v: &Value) -> Option<ProjectRecord> {
    Some(ProjectRecord {
        id: v["id"].as_str()?.into(),
        title: v["title"].as_str().unwrap_or("Project").into(),
        workspace_root: v["workspaceRoot"].as_str()?.into(),
        archived: v["archivedAt"].is_string(),
    })
}

fn value_to_project_reconcile(v: &Value, idx: usize) -> Result<(ProjectRecord, bool), String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("Shell snapshot project record at index {idx} is not an object."))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_valid_id(s))
        .ok_or_else(|| {
            format!("Shell snapshot project record at index {idx} is missing a valid `id`.")
        })?;
    let workspace_root = obj
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "Shell snapshot project record at index {idx} is missing a valid `workspaceRoot`."
            )
        })?;
    let (title, invalid_title) = match obj.get("title") {
        Some(Value::String(s)) => (s.as_str(), false),
        None | Some(Value::Null) => ("Project", true),
        Some(_) => {
            return Err(format!(
                "Shell snapshot project record at index {idx} has a non-string `title`."
            ));
        }
    };
    let archived = match obj.get("archivedAt") {
        None | Some(Value::Null) => false,
        Some(Value::String(_)) => true,
        Some(_) => {
            return Err(format!(
                "Shell snapshot project record at index {idx} has an invalid `archivedAt`."
            ));
        }
    };
    Ok((
        ProjectRecord {
            id: id.into(),
            title: title.into(),
            workspace_root: workspace_root.into(),
            archived,
        },
        invalid_title,
    ))
}

pub(super) fn parse_shell_thread(env_id: &str, v: &Value) -> ThreadShellRecord {
    let meta = parse_meta(env_id, v);
    let mut pending_request_ids: Vec<String> = v["pendingRequestIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    // Pinned T3 v0.1.14 `OrchestrationV2ThreadShell` reports the active pending request via
    // `pendingRuntimeRequest: { id, ... }`.
    if let Some(id) = v["pendingRuntimeRequest"]["id"].as_str()
        && !pending_request_ids.iter().any(|existing| existing == id)
    {
        pending_request_ids.push(id.to_owned());
    }
    ThreadShellRecord {
        meta,
        pending_request_ids,
        queued_count: v["queuedCount"].as_u64().unwrap_or(0) as usize,
        last_run_failed: v["lastRunFailed"] == true || v["lastRunStatus"] == "failed",
    }
}

fn parse_shell_thread_strict(
    env_id: &str,
    v: &Value,
    idx: usize,
    field: &str,
) -> Result<ThreadShellRecord, String> {
    let obj = v.as_object().ok_or_else(|| {
        format!("Shell snapshot `{field}` contains a malformed thread record at index {idx}.")
    })?;
    let has_valid_id = match obj.get("id") {
        Some(Value::String(s)) if is_valid_id(s) => true,
        None | Some(Value::Null) => matches!(
            obj.get("threadId"),
            Some(Value::String(s)) if is_valid_id(s)
        ),
        Some(_) => {
            return Err(format!(
                "Shell snapshot `{field}` record at index {idx} has an invalid `id`."
            ));
        }
    };
    if !has_valid_id {
        return Err(format!(
            "Shell snapshot `{field}` record at index {idx} is missing a valid `id` or `threadId`."
        ));
    }
    if !matches!(
        obj.get("projectId"),
        Some(Value::String(s)) if is_valid_id(s)
    ) {
        return Err(format!(
            "Shell snapshot `{field}` record at index {idx} is missing a valid `projectId`."
        ));
    }
    Ok(parse_shell_thread(env_id, v))
}

fn parse_shell_threads_array(
    env_id: &str,
    parent: &Value,
    field: &str,
) -> (Vec<ThreadShellRecord>, Option<String>) {
    let Some(raw) = parent.get(field).and_then(Value::as_array) else {
        return (
            Vec::new(),
            Some(format!(
                "Shell snapshot is missing a valid `{field}` array."
            )),
        );
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut err = None;
    for (idx, v) in raw.iter().enumerate() {
        match parse_shell_thread_strict(env_id, v, idx, field) {
            Ok(rec) => out.push(rec),
            Err(msg) => {
                err.get_or_insert(msg);
            }
        }
    }
    (out, err)
}

fn parse_workflows(p: &Value) -> Vec<WorkflowSummary> {
    p["workflows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect()
}

pub(super) fn parse_shell(env_id: &str, frame: &Value) -> Result<ShellSnapshot, EnvironmentError> {
    // T3 v0.1.14 `OrchestrationV2ShellStreamItem` uses `snapshot`; accept `projection` for compatibility.
    // Preserves normal loads and keeps `archivedThreads` out of active `threads`.
    let p = if frame["snapshot"].is_object() {
        &frame["snapshot"]
    } else {
        &frame["projection"]
    };
    let projects = p["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(value_to_project)
        .collect();
    let threads = p["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| parse_shell_thread(env_id, v))
        .collect();
    Ok(ShellSnapshot {
        projects,
        threads,
        workflows: parse_workflows(p),
    })
}

pub(super) fn parse_shell_for_reconcile(
    env_id: &str,
    frame: &Value,
) -> Result<ReconcileShellSnapshot, EnvironmentError> {
    let p = match frame.get("snapshot") {
        Some(v) if v.is_object() => v,
        None | Some(Value::Null) => match frame.get("projection") {
            Some(v) if v.is_object() => v,
            _ => {
                return Err(EnvironmentError::Unconfirmed(
                    "Shell snapshot is missing a valid `snapshot` or `projection` object.".into(),
                ));
            }
        },
        Some(_) => {
            return Err(EnvironmentError::Unconfirmed(
                "Shell snapshot `snapshot` field is not an object.".into(),
            ));
        }
    };
    let mut projects = Vec::new();
    let mut projects_invalid_title = Vec::new();
    let mut projects_error = None;
    match p.get("projects").and_then(Value::as_array) {
        Some(raw) => {
            for (idx, v) in raw.iter().enumerate() {
                match value_to_project_reconcile(v, idx) {
                    Ok((proj, invalid_title)) => {
                        if invalid_title {
                            projects_invalid_title.push(proj.id.clone());
                        }
                        projects.push(proj);
                    }
                    Err(msg) => {
                        if let Some(id) = v
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| is_valid_id(s))
                            && !projects_invalid_title.iter().any(|existing| existing == id)
                        {
                            projects_invalid_title.push(id.to_owned());
                        }
                        projects_error.get_or_insert(msg);
                    }
                }
            }
        }
        None => {
            projects_error = Some("Shell snapshot is missing a valid `projects` array.".into());
        }
    }
    let (threads, threads_error) = parse_shell_threads_array(env_id, p, "threads");
    let (archived_vec, archived_error) = parse_shell_threads_array(env_id, p, "archivedThreads");
    let archived_threads = if archived_error.is_none() {
        Some(archived_vec)
    } else {
        None
    };
    Ok(ReconcileShellSnapshot {
        shell: ShellSnapshot {
            projects,
            threads,
            workflows: parse_workflows(p),
        },
        archived_threads,
        projects_invalid_title,
        projects_error,
        threads_error,
        archived_error,
    })
}

fn parse_lineage(v: &Value) -> (Option<String>, ThreadLineage) {
    let raw = &v["lineage"];
    let parent_from_lineage = raw["parentThreadId"].as_str().map(str::to_owned);
    let legacy_parent = v["parentThreadId"].as_str().map(str::to_owned);
    let delegated_parent = v["delegatedFrom"]["threadId"].as_str().map(str::to_owned);
    let parent_thread_id = parent_from_lineage
        .clone()
        .or(legacy_parent)
        .or(delegated_parent);
    let side_chat = raw["sideChat"] == true && parent_thread_id.is_some();
    let lineage = ThreadLineage {
        parent_thread_id: parent_thread_id.clone(),
        root_thread_id: raw["rootThreadId"].as_str().map(str::to_owned),
        relationship_to_parent: raw["relationshipToParent"].as_str().map(str::to_owned),
        side_chat,
        workflow_step: raw["workflowStep"] == true,
        creation_source: v["creationSource"].as_str().map(str::to_owned),
    };
    (parent_thread_id, lineage)
}

fn parse_meta(env_id: &str, v: &Value) -> ThreadMeta {
    let model = &v["modelSelection"];
    let (parent_thread_id, lineage) = parse_lineage(v);
    let options = model["options"]
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, val)| {
                    val.as_str()
                        .map(|s| (k.clone(), s.to_owned()))
                        .or_else(|| val.as_bool().map(|b| (k.clone(), b.to_string())))
                        .or_else(|| val.as_i64().map(|n| (k.clone(), n.to_string())))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: v["id"]
            .as_str()
            .or_else(|| v["threadId"].as_str())
            .unwrap_or_default()
            .into(),
        project_id: v["projectId"].as_str().unwrap_or_default().into(),
        title: v["title"].as_str().unwrap_or("Untitled").into(),
        status: v["status"].as_str().unwrap_or("idle").into(),
        active_run_id: v["activeRunId"].as_str().map(str::to_owned),
        parent_thread_id,
        lineage,
        worktree_path: v["workspacePath"]
            .as_str()
            .or_else(|| v["worktreePath"].as_str())
            .map(str::to_owned),
        branch: v["branch"].as_str().map(str::to_owned),
        model: model
            .get("model")
            .and_then(Value::as_str)
            .map(|m| ModelSelection {
                instance_id: model["instanceId"].as_str().unwrap_or_default().into(),
                model: m.into(),
                options,
            }),
        runtime_mode: RuntimeMode::from_t3_str(v["runtimeMode"].as_str().unwrap_or("full-access")),
        interaction_mode: InteractionMode::from_t3_str(
            v["interactionMode"].as_str().unwrap_or("default"),
        ),
        settled: v["settledOverride"] == "settled",
        updated_at: v["updatedAt"].as_str().map(str::to_owned),
    }
}

pub(super) fn parse_thread(
    env_id: &str,
    frame: &Value,
    shell: Option<&ShellSnapshot>,
) -> Result<ThreadSnapshotData, EnvironmentError> {
    let p = &frame["projection"];
    let thread = &p["thread"];
    let mut meta = parse_meta(env_id, thread);
    let messages: Vec<TranscriptMessage> = p["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(TranscriptMessage {
                id: v["id"].as_str()?.into(),
                role: v["role"].as_str()?.into(),
                text: v["text"].as_str().unwrap_or_default().into(),
                run_id: v["runId"].as_str().map(str::to_owned),
                streaming: v["streaming"] == true,
            })
        })
        .collect();
    let activity = p["turnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    let pending_requests = Requests::snapshot(frame)
        .map(|s| s.requests)
        .unwrap_or_default();

    // Pinned T3 v0.1.14 `OrchestrationV2ThreadProjection` exposes queued/held follow-ups via
    // `projection.runs` (`status == "queued"` + `userMessageId` / `queueHeld`) rather than a
    // pre-materialized `queuedMessages` list; support both formats.
    let mut queued_messages: Vec<QueuedMessage> = p["queuedMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    if let Some(runs) = p["runs"].as_array() {
        if meta.active_run_id.is_none()
            && let Some(active) = runs.iter().rev().find(|r| {
                matches!(
                    r["status"].as_str(),
                    Some("preparing" | "starting" | "running" | "waiting")
                )
            })
        {
            meta.active_run_id = active["id"].as_str().map(str::to_owned);
            if meta.status == "idle"
                && let Some(st) = active["status"].as_str()
            {
                meta.status = st.to_owned();
            }
        }
        if queued_messages.is_empty() {
            let mut queued_runs: Vec<(u64, u64, QueuedMessage)> = Vec::new();
            for run in runs {
                let status = run["status"].as_str().unwrap_or_default();
                if !matches!(status, "queued" | "held") {
                    continue;
                }
                let Some(run_id) = run["id"].as_str() else {
                    continue;
                };
                let text = run["userMessageId"]
                    .as_str()
                    .and_then(|mid| messages.iter().find(|m| m.id == mid))
                    .or_else(|| {
                        messages
                            .iter()
                            .find(|m| m.run_id.as_deref() == Some(run_id) && m.role == "user")
                    })
                    .map(|m| m.text.clone())
                    .or_else(|| run["text"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                let held = run["queueHeld"] == true || status == "held";
                let queue_pos = run["queuePosition"].as_u64().unwrap_or(u64::MAX);
                let ordinal = run["ordinal"].as_u64().unwrap_or(u64::MAX);
                queued_runs.push((
                    queue_pos,
                    ordinal,
                    QueuedMessage {
                        id: run_id.to_owned(),
                        text,
                        held,
                    },
                ));
            }
            queued_runs.sort_by_key(|(pos, ord, _)| (*pos, *ord));
            queued_messages = queued_runs.into_iter().map(|(_, _, q)| q).collect();
        }
    }

    let project_root = p["project"]["workspaceRoot"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            shell.and_then(|s| {
                s.projects
                    .iter()
                    .find(|proj| proj.id == meta.project_id)
                    .map(|proj| proj.workspace_root.clone())
            })
        })
        .unwrap_or_default();

    let context_usage = p["thread"]["contextUsage"]
        .as_object()
        .and_then(|v| serde_json::from_value::<ContextUsage>(Value::Object(v.clone())).ok());
    let attention = ThreadAttention {
        state: if !pending_requests.is_empty() {
            AttentionState::Blocked
        } else if meta.status == "failed" {
            AttentionState::Failed
        } else if meta.active_run_id.is_some() {
            AttentionState::Working
        } else {
            AttentionState::Idle
        },
        has_deferred: false,
        deferred_request_ids: Vec::new(),
        queued_count: queued_messages.len(),
        bubbled_blocked: false,
    };
    Ok(ThreadSnapshotData {
        meta,
        project_root,
        messages,
        activity,
        pending_requests,
        queued_messages,
        context_usage,
        attention,
    })
}

pub(super) fn parse_skill_with_scope(value: &Value, default_scope: &str) -> Option<Skill> {
    if value["enabled"] == false || value["userInvocable"] == false {
        return None;
    }
    let name = one_line(value["name"].as_str()?);
    if name.is_empty() {
        return None;
    }
    Some(Skill {
        name,
        description: one_line(
            value["shortDescription"]
                .as_str()
                .or_else(|| value["description"].as_str())
                .unwrap_or_default(),
        ),
        scope: one_line(value["scope"].as_str().unwrap_or(default_scope)),
        path: value["path"].as_str().unwrap_or_default().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_shell_reconcile_flags_incomplete_archived_and_invalid_titles() {
        for frame in [json!({}), json!({ "snapshot": "bad" })] {
            assert!(matches!(
                parse_shell_for_reconcile("local", &frame),
                Err(EnvironmentError::Unconfirmed(_))
            ));
        }
        // Missing/non-array/malformed projects set projects_error.
        for frame in [
            json!({ "snapshot": { "threads": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": "bad", "threads": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [{ "id": "p1" }], "threads": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [{ "id": " p1 ", "workspaceRoot": "/w" }], "threads": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [{ "id": "p1", "workspaceRoot": "/w", "archivedAt": true }], "threads": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [{ "id": "p1", "workspaceRoot": "/w", "title": 42 }], "threads": [], "archivedThreads": [] } }),
        ] {
            let snap = parse_shell_for_reconcile("local", &frame).unwrap();
            assert!(
                snap.projects_error.is_some(),
                "expected projects_error for {frame}"
            );
        }
        // Missing/non-array/malformed threads set threads_error.
        for frame in [
            json!({ "snapshot": { "projects": [], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": {}, "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": [{ "id": "t1" }], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": [{ "id": "", "projectId": "p1" }], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": [{ "id": "t1", "projectId": "" }], "archivedThreads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": [{ "id": 123, "projectId": "p1" }], "archivedThreads": [] } }),
        ] {
            let snap = parse_shell_for_reconcile("local", &frame).unwrap();
            assert!(
                snap.threads_error.is_some(),
                "expected threads_error for {frame}"
            );
        }
        // Missing/null/non-array/malformed archivedThreads clear archived_threads & set archived_error.
        for frame in [
            json!({ "snapshot": { "projects": [], "threads": [] } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": null } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": {} } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": ["bad"] } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": [{ "id": "a1" }] } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": [{ "id": "", "projectId": "p1" }] } }),
            json!({ "snapshot": { "projects": [], "threads": [], "archivedThreads": [{ "id": "a1", "projectId": 99 }] } }),
        ] {
            let snap = parse_shell_for_reconcile("local", &frame).unwrap();
            assert!(
                snap.archived_threads.is_none(),
                "expected archived_threads=None for {frame}"
            );
            assert!(
                snap.archived_error.is_some(),
                "expected archived_error for {frame}"
            );
        }
        // Missing/null title defaults to "Project" in shell but is flagged in projects_invalid_title.
        let missing_title = json!({
            "snapshot": {
                "projects": [
                    { "id": "p1", "workspaceRoot": "/w1" },
                    { "id": "p2", "title": null, "workspaceRoot": "/w2" },
                    { "id": "p3", "title": "Project", "workspaceRoot": "/w3" }
                ],
                "threads": [{ "id": "t1", "projectId": "p1" }],
                "archivedThreads": [{ "threadId": "a1", "projectId": "p2" }]
            }
        });
        let snap = parse_shell_for_reconcile("local", &missing_title).unwrap();
        assert!(snap.projects_error.is_none());
        assert!(snap.threads_error.is_none());
        assert!(snap.archived_error.is_none());
        assert_eq!(snap.projects_invalid_title, vec!["p1", "p2"]);
        assert_eq!(snap.shell.projects[0].title, "Project");
        assert_eq!(snap.shell.projects[2].title, "Project");
        assert_eq!(snap.shell.threads.len(), 1);
        assert_eq!(snap.shell.threads[0].meta.thread_id, "t1");
        assert_eq!(snap.archived_threads.as_ref().unwrap().len(), 1);
        assert_eq!(
            snap.archived_threads.as_ref().unwrap()[0].meta.thread_id,
            "a1"
        );
    }

    #[test]
    fn parse_shell_preserves_normal_loads_and_excludes_archived_threads() {
        let frame = json!({
            "projection": {
                "projects": [
                    { "id": "p1", "workspaceRoot": "/repo", "archivedAt": null },
                    { "id": "dropped-missing-root" }
                ],
                "threads": [{ "threadId": "t1", "projectId": "p1" }],
                "archivedThreads": [{ "id": "a1", "projectId": "p1" }],
                "workflows": [{ "bad": true }]
            }
        });
        let snap = parse_shell("local", &frame).unwrap();
        assert_eq!(snap.projects.len(), 1);
        assert_eq!(snap.projects[0].title, "Project");
        assert!(!snap.projects[0].archived);
        assert_eq!(snap.threads.len(), 1);
        assert_eq!(snap.threads[0].meta.thread_id, "t1");
        assert!(snap.workflows.is_empty());
    }
}
