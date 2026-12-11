//! Pending approval & user-input request decoding and ADR-0003 recheck state machine.
//!
//! # Contract (ADR-0003)
//! Penguins must check a fresh T3 Code snapshot before dispatching any approval or question
//! answer so requests resolved elsewhere are never double-dispatched, and unconfirmed
//! transport failures require a fresh snapshot check before explicit retry.

mod pending;

pub use pending::{PendingRequests, RequestTrigger, ResponseOutcome, Selection};

use crate::{one_line, terminal_text};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Dispatch failure classification for T3 Code command mutations (ADR-0003).
///
/// Distinguishes pre-send errors, definitive server rejections, and ambiguous
/// transport/interruption failures whose delivery must be rechecked against a
/// fresh snapshot before retrying.
#[derive(Debug)]
pub enum DispatchError {
    BeforeSend(Box<dyn std::error::Error>),
    Rejected(String),
    Unconfirmed(Box<dyn std::error::Error>),
}

impl fmt::Display for DispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforeSend(error) => error.fmt(formatter),
            Self::Rejected(message) => formatter.write_str(message),
            Self::Unconfirmed(error) => write!(
                formatter,
                "T3 Code did not confirm the command. Check the thread before trying again. {error}"
            ),
        }
    }
}

impl std::error::Error for DispatchError {}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    ApprovalRequest {
        #[serde(rename = "requestId")]
        id: String,
        #[serde(rename = "requestKind")]
        kind: String,
        prompt: Option<String>,
        reason: Option<String>,
        options: Option<Vec<Decision>>,
    },
    UserInputRequest {
        #[serde(rename = "requestId")]
        id: String,
        questions: Vec<Question>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    Decision(String),
    Answers(Map<String, Value>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    pub decision: String,
    pub label: String,
    pub warning: Option<String>,
}

pub fn default_decisions() -> Vec<Decision> {
    vec![
        Decision {
            decision: "accept".into(),
            label: "Approve once".into(),
            warning: None,
        },
        Decision {
            decision: "decline".into(),
            label: "Decline".into(),
            warning: None,
        },
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<Choice>,
    pub initial_answer: Option<String>,
    #[serde(default)]
    pub multi_select: bool,
    pub allow_custom_answer: Option<bool>,
    pub required: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Choice {
    pub label: String,
    pub description: String,
    pub value: Option<String>,
}

#[derive(Default)]
pub struct Requests {
    pending: BTreeSet<String>,
    items: BTreeMap<String, Request>,
}

#[derive(Clone, Debug, Default)]
pub struct RequestSnapshot {
    pub requests: Vec<Request>,
    pub states: BTreeMap<String, RequestState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestState {
    Ready,
    Unavailable,
    Resolved,
}

impl RequestSnapshot {
    pub fn state(&self, id: &str) -> RequestState {
        self.states
            .get(id)
            .copied()
            .unwrap_or(RequestState::Resolved)
    }
}

impl Requests {
    pub fn snapshot(frame: &Value) -> crate::t3::Result<RequestSnapshot> {
        let projection = &frame["projection"];
        let runtime_requests = projection["runtimeRequests"]
            .as_array()
            .ok_or("T3 Code's snapshot omitted runtime request state.")?;
        let mut states = BTreeMap::new();
        for request in runtime_requests {
            let id = request["id"]
                .as_str()
                .ok_or("T3 Code returned a request without an ID.")?;
            let state = match request["status"].as_str() {
                Some("pending") if request_accepts_response(request) => RequestState::Ready,
                Some("pending") => RequestState::Unavailable,
                Some(_) => RequestState::Resolved,
                None => return Err("T3 Code returned a request without a status.".into()),
            };
            states.insert(id.to_owned(), state);
        }
        let requests = Self::default()
            .update(frame)
            .ok_or("T3 Code did not return a request snapshot.")?;
        Ok(RequestSnapshot { requests, states })
    }

    pub fn update(&mut self, frame: &Value) -> Option<Vec<Request>> {
        match frame["kind"].as_str() {
            Some("snapshot") => {
                self.pending.clear();
                self.items.clear();
                let projection = &frame["projection"];
                for state in projection["runtimeRequests"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    self.set_state(state);
                }
                for item in projection["turnItems"].as_array().into_iter().flatten() {
                    self.set_item(item);
                }
            }
            Some("event") => {
                let event = &frame["event"];
                match event["type"].as_str() {
                    Some("runtime-request.updated") => self.set_state(&event["payload"]),
                    Some("turn-item.updated") => {
                        if !self.set_item(&event["payload"]) {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(
            self.items
                .values()
                .filter(|item| self.pending.contains(item.id()))
                .cloned()
                .collect(),
        )
    }

    fn set_state(&mut self, state: &Value) {
        if let Some(id) = state["id"].as_str() {
            let available = state["status"] == "pending" && request_accepts_response(state);
            if available {
                self.pending.insert(id.to_owned());
            } else {
                self.pending.remove(id);
            }
        }
    }

    fn set_item(&mut self, item: &Value) -> bool {
        if !matches!(
            item["type"].as_str(),
            Some("approval_request" | "user_input_request")
        ) {
            return false;
        }
        if let Ok(request) = serde_json::from_value::<Request>(item.clone()) {
            self.items.insert(request.id().to_owned(), request);
        }
        true
    }
}

fn request_accepts_response(state: &Value) -> bool {
    matches!(
        state["responseCapability"]["type"].as_str(),
        Some("live" | "message")
    )
}

impl Request {
    pub fn id(&self) -> &str {
        match self {
            Self::ApprovalRequest { id, .. } | Self::UserInputRequest { id, .. } => id,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::ApprovalRequest {
                kind,
                prompt,
                reason,
                ..
            } => {
                let mut summary = format!("Approval requested · {}", one_line(kind));
                for detail in [prompt, reason].into_iter().flatten() {
                    summary.push('\n');
                    summary.push_str(&terminal_text(detail));
                }
                summary
            }
            Self::UserInputRequest { questions, .. } => {
                let mut summary = String::from("T3 Code has a question.");
                for question in questions {
                    summary.push('\n');
                    summary.push_str(&terminal_text(&question.question));
                }
                summary
            }
        }
    }
}

fn select_option<'a, T>(input: &str, options: &'a [T]) -> Option<&'a T> {
    let index = input.parse::<usize>().ok()?.checked_sub(1)?;
    options.get(index)
}

impl Question {
    /// Parses a free-form or `#index` answer string against this question's constraints.
    pub fn answer(&self, input: &str) -> Option<Value> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return match (self.multi_select, self.required, self.options.is_empty()) {
                (true, None | Some(false), _) => Some(json!([])),
                (false, Some(false), true) => Some(json!("")),
                _ => None,
            };
        }
        if trimmed.starts_with('#') && !self.options.is_empty() {
            let choices = trimmed
                .split_whitespace()
                .map(|part| {
                    let choice = select_option(part.strip_prefix('#')?, &self.options)?;
                    Some(choice.value.as_deref().unwrap_or(&choice.label))
                })
                .collect::<Option<Vec<_>>>()?;
            if self.multi_select {
                let mut unique = Vec::new();
                for choice in choices {
                    if !unique.contains(&choice) {
                        unique.push(choice);
                    }
                }
                return Some(json!(unique));
            }
            return (choices.len() == 1).then(|| json!(choices[0]));
        }
        (self.allow_custom_answer != Some(false)).then(|| json!(input))
    }
}
