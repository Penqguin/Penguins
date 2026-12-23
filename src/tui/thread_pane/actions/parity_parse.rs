//! Pure command parsing and question-lookup helpers for parity slash commands (L3/L4/L5).

use super::parity::PendingSignalLookup;
use crate::env::local_cli::desktop::sanitize_bounded_line;
use crate::env::local_cli::workflows::{
    WorkflowCancelRequest, WorkflowListQuery, WorkflowOperation, WorkflowQuestionsQuery,
    WorkflowResumeRequest, WorkflowRunStatus, WorkflowShowQuery, WorkflowSignalRequest,
    WorkflowStartRequest, WorkflowWithdrawRequest, deterministic_signal_id,
};

pub(super) enum ParsedWorkflowCommand {
    Read(WorkflowOperation),
    Confirm {
        op: WorkflowOperation,
        summary_lines: Vec<String>,
        warning: String,
        run_id_hint: Option<String>,
    },
    SignalLookup(PendingSignalLookup),
}

pub(super) fn parse_workflow_command(
    env_id: &str,
    raw: &str,
) -> Result<ParsedWorkflowCommand, String> {
    let tokens = split_shell_tokens(raw)?;
    let Some((sub, rest)) = tokens.split_first() else {
        let op = WorkflowOperation::List(WorkflowListQuery::default());
        op.validate().map_err(|e| e.to_string())?;
        return Ok(ParsedWorkflowCommand::Read(op));
    };

    match sub.as_str() {
        "list" => {
            let mut query = WorkflowListQuery::default();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--status" => {
                        let v = rest.get(i + 1).ok_or("Missing value after `--status`.")?;
                        query.status = Some(parse_workflow_status(v)?);
                        i += 2;
                    }
                    "--tag" => {
                        query.tag = Some(
                            rest.get(i + 1)
                                .ok_or("Missing value after `--tag`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--subject" => {
                        query.subject = Some(
                            rest.get(i + 1)
                                .ok_or("Missing value after `--subject`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--limit" => {
                        let v = rest.get(i + 1).ok_or("Missing value after `--limit`.")?;
                        query.limit = Some(v.parse::<u32>().map_err(|_| "Invalid `--limit`.")?);
                        i += 2;
                    }
                    "--before" => {
                        query.before = Some(
                            rest.get(i + 1)
                                .ok_or("Missing value after `--before`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "Unexpected argument `{other}` for `/workflows list`."
                        ));
                    }
                }
            }
            let op = WorkflowOperation::List(query);
            op.validate().map_err(|e| e.to_string())?;
            Ok(ParsedWorkflowCommand::Read(op))
        }
        "show" => {
            let [run_id] = rest else {
                return Err("Usage: /workflows show <run-id>".into());
            };
            let op = WorkflowOperation::Show(WorkflowShowQuery::new(run_id));
            op.validate().map_err(|e| e.to_string())?;
            Ok(ParsedWorkflowCommand::Read(op))
        }
        "questions" => {
            let mut query = WorkflowQuestionsQuery::default();
            match rest {
                [] => {}
                [flag, kind] if flag == "--kind" => query.kind = Some(kind.clone()),
                _ => return Err("Usage: /workflows questions [--kind <kind>]".into()),
            }
            let op = WorkflowOperation::Questions(query);
            op.validate().map_err(|e| e.to_string())?;
            Ok(ParsedWorkflowCommand::Read(op))
        }
        "start" => {
            let Some((workflow, flags)) = rest.split_first() else {
                return Err(
                    "Usage: /workflows start <workflow> [--key <idempotency-key>] [--input <json>]"
                        .into(),
                );
            };
            let (mut key, mut input_json) = (None, None);
            let mut i = 0;
            while i < flags.len() {
                match flags[i].as_str() {
                    "--key" => {
                        key = Some(
                            flags
                                .get(i + 1)
                                .ok_or("Missing value after `--key`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--input" => {
                        input_json = Some(
                            flags
                                .get(i + 1)
                                .ok_or("Missing value after `--input`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "Unexpected argument `{other}` for `/workflows start`."
                        ));
                    }
                }
            }
            let op = WorkflowOperation::Start(WorkflowStartRequest {
                workflow: workflow.clone(),
                idempotency_key: key.clone(),
                input_json: input_json.clone(),
            });
            op.validate().map_err(|e| e.to_string())?;
            let mut summary = vec![format!("Workflow:  {workflow}")];
            if let Some(k) = key {
                summary.push(format!("Key:       {k}"));
            }
            if let Some(inp) = input_json {
                summary.push(format!("Input:     {inp}"));
            }
            Ok(ParsedWorkflowCommand::Confirm {
                op,
                summary_lines: summary,
                warning: "Starts a new workflow run on the local environment.".into(),
                run_id_hint: None,
            })
        }
        "resume" => {
            let [run_id] = rest else {
                return Err("Usage: /workflows resume <run-id>".into());
            };
            let op = WorkflowOperation::Resume(WorkflowResumeRequest {
                run_id: run_id.clone(),
            });
            op.validate().map_err(|e| e.to_string())?;
            Ok(ParsedWorkflowCommand::Confirm {
                op,
                summary_lines: vec![format!("Run ID:    {run_id}")],
                warning: "Resumes this paused workflow run.".into(),
                run_id_hint: Some(run_id.clone()),
            })
        }
        "cancel" => {
            let Some((run_id, tail)) = rest.split_first() else {
                return Err("Usage: /workflows cancel <run-id> [--reason <text>]".into());
            };
            let reason = parse_optional_reason(tail, "cancel")?;
            let op = WorkflowOperation::Cancel(WorkflowCancelRequest {
                run_id: run_id.clone(),
                reason: reason.clone(),
            });
            op.validate().map_err(|e| e.to_string())?;
            let mut summary = vec![format!("Run ID:    {run_id}")];
            if let Some(r) = reason {
                summary.push(format!("Reason:    {r}"));
            }
            Ok(ParsedWorkflowCommand::Confirm {
                op,
                summary_lines: summary,
                warning: "Cancels this workflow run and stops active waits.".into(),
                run_id_hint: Some(run_id.clone()),
            })
        }
        "withdraw" => {
            if rest.len() < 2 {
                return Err(
                    "Usage: /workflows withdraw <run-id> <wait> --asked-at <ts> [--reason <text>]"
                        .into(),
                );
            }
            let run_id = rest[0].clone();
            let wait = rest[1].clone();
            let mut reason = None;
            let mut expected_asked_at = None;
            let mut i = 2;
            while i < rest.len() {
                let tok = rest[i].as_str();
                if tok == "--reason" {
                    reason = Some(
                        rest.get(i + 1)
                            .ok_or("Missing value after `--reason`.")?
                            .clone(),
                    );
                    i += 2;
                } else if tok == "--asked-at" {
                    expected_asked_at = Some(
                        rest.get(i + 1)
                            .ok_or("Missing value after `--asked-at`.")?
                            .clone(),
                    );
                    i += 2;
                } else if let Some(ts) = tok.strip_prefix("--asked-at=") {
                    if ts.trim().is_empty() {
                        return Err("Missing value after `--asked-at=`.".into());
                    }
                    expected_asked_at = Some(ts.to_owned());
                    i += 1;
                } else if reason.is_none() && !tok.starts_with('-') {
                    reason = Some(rest[i..].join(" "));
                    break;
                } else {
                    return Err(format!(
                        "Unexpected argument `{tok}` for `/workflows withdraw`."
                    ));
                }
            }
            let Some(ts) = expected_asked_at else {
                return Err(
                    "Missing required `--asked-at <ts>` for `/workflows withdraw`. Copy `askedAt=<ts>` from `/workflows questions`."
                        .into(),
                );
            };
            let op = WorkflowOperation::Withdraw(WorkflowWithdrawRequest {
                run_id: run_id.clone(),
                wait: wait.clone(),
                reason: reason.clone(),
                expected_asked_at: Some(ts.clone()),
            });
            op.validate().map_err(|e| e.to_string())?;
            let mut summary = vec![
                format!("Run ID:    {run_id}"),
                format!("Wait:      {wait}"),
                format!("Asked at:  {ts}"),
            ];
            if let Some(r) = reason {
                summary.push(format!("Reason:    {r}"));
            }
            Ok(ParsedWorkflowCommand::Confirm {
                op,
                summary_lines: summary,
                warning: "Withdraws this open workflow wait.".into(),
                run_id_hint: Some(run_id),
            })
        }
        "signal" => {
            if rest.len() < 3 {
                return Err(
                    "Usage: /workflows signal <run-id> <wait> <choice-or-json> [--asked-at <ts>]"
                        .into(),
                );
            }
            let run_id = rest[0].clone();
            let wait = rest[1].clone();
            let choice = parse_signal_choice(&rest[2])?;
            let mut asked_at = None;
            let mut i = 3;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--asked-at" => {
                        asked_at = Some(
                            rest.get(i + 1)
                                .ok_or("Missing value after `--asked-at`.")?
                                .clone(),
                        );
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "Unexpected argument `{other}` for `/workflows signal`."
                        ));
                    }
                }
            }
            if let Some(ts) = asked_at {
                let signal_id = deterministic_signal_id(env_id, &run_id, &wait, &ts, &choice);
                let req = WorkflowSignalRequest {
                    run_id: run_id.clone(),
                    wait: wait.clone(),
                    asked_at: ts.clone(),
                    choice: choice.clone(),
                    signal_id: signal_id.clone(),
                };
                req.validate().map_err(|e| e.to_string())?;
                Ok(ParsedWorkflowCommand::Confirm {
                    op: WorkflowOperation::Signal(req),
                    summary_lines: vec![
                        format!("Run ID:    {run_id}"),
                        format!("Wait:      {wait}"),
                        format!("Asked at:  {ts}"),
                        format!("Choice:    {choice}"),
                        format!("Signal ID: {signal_id}"),
                    ],
                    warning: "Sends this signal choice once to the waiting workflow question."
                        .into(),
                    run_id_hint: Some(run_id),
                })
            } else {
                // Pre-validate shape before issuing the read-only questions lookup.
                let probe = WorkflowSignalRequest {
                    run_id: run_id.clone(),
                    wait: wait.clone(),
                    asked_at: "pending-lookup".into(),
                    choice: choice.clone(),
                    signal_id: "pending-lookup".into(),
                };
                probe.validate().map_err(|e| e.to_string())?;
                Ok(ParsedWorkflowCommand::SignalLookup(PendingSignalLookup {
                    env_id: env_id.to_owned(),
                    run_id,
                    wait,
                    choice,
                }))
            }
        }
        other => Err(format!(
            "Unknown /workflows subcommand `{}`. Expected list, show, questions, start, resume, cancel, signal, or withdraw.",
            sanitize_bounded_line(other, 64, None)
        )),
    }
}

fn parse_signal_choice(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let val: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|e| format!("Invalid signal JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or("Signal JSON must be an object with a `choice` string.")?;
        if obj.keys().any(|k| k != "choice") {
            return Err("Signal JSON supports only the `choice` field.".into());
        }
        let choice = obj
            .get("choice")
            .and_then(serde_json::Value::as_str)
            .ok_or("Signal JSON must contain a string `choice` field.")?;
        Ok(choice.to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

fn parse_optional_reason(tail: &[String], cmd: &str) -> Result<Option<String>, String> {
    match tail {
        [] => Ok(None),
        [flag, reason] if flag == "--reason" => Ok(Some(reason.clone())),
        [first, ..] if first.starts_with('-') => {
            Err(format!("Unexpected flag `{first}` for `/workflows {cmd}`."))
        }
        parts => Ok(Some(parts.join(" "))),
    }
}

fn parse_workflow_status(raw: &str) -> Result<WorkflowRunStatus, String> {
    match raw.to_ascii_lowercase().as_str() {
        "running" => Ok(WorkflowRunStatus::Running),
        "waiting" => Ok(WorkflowRunStatus::Waiting),
        "paused" => Ok(WorkflowRunStatus::Paused),
        "completed" => Ok(WorkflowRunStatus::Completed),
        "stopped" => Ok(WorkflowRunStatus::Stopped),
        "cancelled" | "canceled" => Ok(WorkflowRunStatus::Cancelled),
        "failed" => Ok(WorkflowRunStatus::Failed),
        _ => Err(format!("Unknown workflow status `{raw}`.")),
    }
}

pub(super) fn find_question_asked_at(
    lines: &[String],
    run_id: &str,
    wait: &str,
) -> Option<(String, Vec<String>)> {
    let prefix = format!("{run_id} {wait} ");
    let line = lines.iter().find(|l| l.starts_with(&prefix))?;
    let asked_at = line
        .rsplit("askedAt=")
        .next()?
        .split_whitespace()
        .next()?
        .trim()
        .to_owned();
    if asked_at.is_empty() {
        return None;
    }
    let choices = line
        .rsplit_once(") askedAt=")
        .and_then(|(before, _)| before.rsplit_once('(').map(|(_, list)| list))
        .map(|list| {
            list.split(" | ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some((asked_at, choices))
}

pub(super) fn split_shell_tokens(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') if ch == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("Unclosed quote in command arguments.".into());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}
