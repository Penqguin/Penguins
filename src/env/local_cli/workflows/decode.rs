//! Decoders, strict schema validation, notice scanning, and error classification for workflows.

use super::display::sanitize_workflow_text as clean;
use super::{
    LocalCliError, WorkflowListPage, WorkflowQuestion, WorkflowRunDetail, WorkflowRunSummary,
    WorkflowSignalAck, WorkflowSignalDelivery, check_choice, id, pe, unsupported, validate_run,
};
use serde_json::{Map, Value};

pub fn decode_list_output(stdout: &[u8], stderr: &[u8]) -> Result<WorkflowListPage, LocalCliError> {
    let runs: Vec<WorkflowRunSummary> =
        serde_json::from_slice(stdout).map_err(|e| parse_err("list", e))?;
    for r in &runs {
        validate_run(r)?;
    }
    let err = String::from_utf8_lossy(stderr);
    Ok(WorkflowListPage {
        runs,
        next_before: parse_next_before_cursor(&err),
        notices: lines_clean(&err),
    })
}

pub fn parse_next_before_cursor(stderr: &str) -> Option<String> {
    let tok = stderr
        .split("pass --before ")
        .nth(1)?
        .split_whitespace()
        .next()?;
    id("before", tok).ok().map(|_| tok.to_owned())
}

pub fn decode_detail_output(stdout: &[u8]) -> Result<WorkflowRunDetail, LocalCliError> {
    let d: WorkflowRunDetail =
        serde_json::from_slice(stdout).map_err(|e| parse_err("detail", e))?;
    validate_run(&d.run)?;
    Ok(d)
}

/// Decodes `t3 workflow questions --json`, failing closed on unknown question schemas.
pub fn decode_questions_output(stdout: &[u8]) -> Result<Vec<WorkflowQuestion>, LocalCliError> {
    let val: Value = serde_json::from_slice(stdout).map_err(|e| parse_err("questions", e))?;
    val.as_array()
        .ok_or_else(|| pe("Expected questions array."))?
        .iter()
        .map(decode_question)
        .collect()
}

fn decode_question(v: &Value) -> Result<WorkflowQuestion, LocalCliError> {
    let obj = v
        .as_object()
        .ok_or_else(|| pe("Expected question object."))?;
    check_kind(obj, "kind")?;
    if let Some(k) = obj.keys().find(|k| {
        !matches!(
            k.as_str(),
            "runId" | "name" | "request" | "kind" | "askedAt" | "thread"
        )
    }) {
        return Err(unsupported(format!(
            "Unknown question field `{}`.",
            clean(k)
        )));
    }
    let req = obj
        .get("request")
        .and_then(Value::as_object)
        .ok_or_else(|| pe("Missing `request`."))?;
    check_kind(req, "kind")?;
    if let Some(k) = req
        .keys()
        .find(|k| !matches!(k.as_str(), "title" | "choices" | "kind"))
    {
        return Err(unsupported(format!(
            "Unknown question field `{}`.",
            clean(k)
        )));
    }
    let q: WorkflowQuestion =
        serde_json::from_value(v.clone()).map_err(|e| parse_err("question", e))?;
    validate_question_schema(&q)?;
    Ok(q)
}

fn check_kind(obj: &Map<String, Value>, field: &str) -> Result<(), LocalCliError> {
    match obj.get(field).filter(|v| !v.is_null()) {
        None => Ok(()),
        Some(v) if v.as_str() == Some("approval") => Ok(()),
        Some(v) => Err(unsupported(format!(
            "Unsupported `{field}`: {}.",
            clean(&v.to_string())
        ))),
    }
}

pub fn validate_question_schema(q: &WorkflowQuestion) -> Result<(), LocalCliError> {
    id("run_id", &q.run_id)?;
    id("wait", &q.name)?;
    id("asked_at", &q.asked_at)?;
    if q.request.title.trim().is_empty() || q.request.choices.is_empty() {
        return Err(unsupported("Empty title or choices."));
    }
    if let (Some(a), Some(b)) = (q.kind, q.request.kind)
        && a != b
    {
        return Err(unsupported("Mismatched question `kind`."));
    }
    for (i, c) in q.request.choices.iter().enumerate() {
        check_choice(c).map_err(|_| unsupported("Invalid question choice."))?;
        if q.request.choices[..i].contains(c) {
            return Err(unsupported("Duplicate question choice."));
        }
    }
    Ok(())
}

pub fn decode_signal_ack(
    signal_id: &str,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<WorkflowSignalAck, LocalCliError> {
    let delivery = match String::from_utf8_lossy(stdout).trim() {
        "Delivered." => WorkflowSignalDelivery::Delivered,
        "Already delivered." => WorkflowSignalDelivery::AlreadyDelivered,
        other => return Err(pe(format!("Unexpected signal output: `{}`.", clean(other)))),
    };
    Ok(WorkflowSignalAck {
        signal_id: signal_id.to_owned(),
        delivery,
        notice: scan_stderr_notice(stderr, None).0,
    })
}

pub fn classify_workflow_error(code: Option<i32>, stderr: &[u8], stdout: &[u8]) -> LocalCliError {
    let raw = if !stderr.is_empty() { stderr } else { stdout };
    let text = clean(&String::from_utf8_lossy(raw));
    let reason = if text.is_empty() {
        format!("Workflow CLI exited {code:?}.")
    } else {
        text
    };
    let low = reason.to_ascii_lowercase();
    let unsup = [
        "unknown subcommand",
        "unknown command",
        "unknown flag",
        "unrecognized flag",
        "unrecognized option",
        "not supported",
        "unsupported",
    ];
    if unsup.iter().any(|n| low.contains(n)) {
        unsupported(reason)
    } else {
        LocalCliError::Rejected {
            exit_code: code,
            reason,
        }
    }
}

pub(super) fn scan_stderr_notice(stderr: &[u8], noop_msg: Option<&str>) -> (Option<String>, bool) {
    let lines = lines_clean(&String::from_utf8_lossy(stderr));
    let noop = noop_msg.is_some_and(|m| lines.iter().any(|l| l.to_ascii_lowercase().contains(m)));
    let notice = (!lines.is_empty()).then(|| lines.join(" | "));
    (notice, noop)
}

fn lines_clean(t: &str) -> Vec<String> {
    t.lines().map(clean).filter(|l| !l.is_empty()).collect()
}

fn parse_err(ctx: &str, e: serde_json::Error) -> LocalCliError {
    pe(format!("Invalid {ctx} JSON: {e}"))
}
