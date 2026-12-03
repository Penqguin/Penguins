use crate::ui::Output;
use crate::{one_line, terminal_text};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

#[derive(Clone, Debug, Deserialize, PartialEq)]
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

#[derive(Debug, PartialEq)]
pub enum Response {
    Decision(String),
    Answers(Map<String, Value>),
}

pub enum Input<T> {
    Answer(T),
    Back,
    Stop,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Decision {
    pub(crate) decision: String,
    pub(crate) label: String,
    pub(crate) warning: Option<String>,
}

pub(crate) fn default_decisions() -> Vec<Decision> {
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

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub(crate) id: String,
    pub(crate) header: String,
    pub(crate) question: String,
    pub(crate) options: Vec<Choice>,
    pub(crate) initial_answer: Option<String>,
    #[serde(default)]
    pub(crate) multi_select: bool,
    pub(crate) allow_custom_answer: Option<bool>,
    pub(crate) required: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Choice {
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) value: Option<String>,
}

#[derive(Default)]
pub struct Requests {
    pending: BTreeSet<String>,
    items: BTreeMap<String, Request>,
}

impl Requests {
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
            let available = state["status"] == "pending"
                && matches!(
                    state["responseCapability"]["type"].as_str(),
                    Some("live" | "message")
                );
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

    pub fn response_plain(
        &self,
        output: &Output,
        status: impl Fn() -> String,
    ) -> crate::t3::Result<Input<Response>> {
        match self {
            Self::ApprovalRequest { options, .. } => {
                let defaults = default_decisions();
                let options = options.as_deref().unwrap_or(&defaults);
                for (index, choice) in options.iter().enumerate() {
                    output.line(format_args!("{}. {}", index + 1, one_line(&choice.label)));
                    if let Some(warning) = &choice.warning {
                        output.line(terminal_text(warning));
                    }
                }
                loop {
                    let input = match readline("Approval (number or /back)", "", &status)? {
                        Input::Answer(input) => input,
                        Input::Back => return Ok(Input::Back),
                        Input::Stop => return Ok(Input::Stop),
                    };
                    if let Some(option) = select_option(input.trim(), options) {
                        return Ok(Input::Answer(Response::Decision(option.decision.clone())));
                    }
                    output.line("Choose one of the listed numbers.");
                }
            }
            Self::UserInputRequest { questions, .. } => {
                let mut answers = Map::new();
                for question in questions {
                    let answer = match question.read_plain(output, &status)? {
                        Input::Answer(answer) => answer,
                        Input::Back => return Ok(Input::Back),
                        Input::Stop => return Ok(Input::Stop),
                    };
                    answers.insert(question.id.clone(), answer);
                }
                Ok(Input::Answer(Response::Answers(answers)))
            }
        }
    }
}

fn readline(
    label: &str,
    initial: &str,
    status: &impl Fn() -> String,
) -> crate::t3::Result<Input<String>> {
    println!("{}", status());
    if initial.is_empty() {
        print!("{label} › ");
    } else {
        print!("{label} [{initial}] › ");
    }
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(Input::Back);
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let value = if trimmed.is_empty() && !initial.is_empty() {
        initial.to_owned()
    } else {
        trimmed.to_owned()
    };
    match value.trim() {
        "/back" => Ok(Input::Back),
        "/stop" => Ok(Input::Stop),
        _ => Ok(Input::Answer(value)),
    }
}

fn select_option<'a, T>(input: &str, options: &'a [T]) -> Option<&'a T> {
    let index = input.parse::<usize>().ok()?.checked_sub(1)?;
    options.get(index)
}

impl Question {
    fn read_plain(
        &self,
        output: &Output,
        status: &impl Fn() -> String,
    ) -> crate::t3::Result<Input<Value>> {
        output.line(format_args!(
            "{}\n{}",
            one_line(&self.header),
            terminal_text(&self.question)
        ));
        for (index, choice) in self.options.iter().enumerate() {
            output.line(format_args!(
                "#{}  {} · {}",
                index + 1,
                one_line(&choice.label),
                one_line(&choice.description)
            ));
        }
        let label = if self.options.is_empty() {
            "Answer (or /back)"
        } else if self.multi_select {
            "Answer (#1 #2 or /back)"
        } else {
            "Answer (#number or /back)"
        };
        let initial = terminal_text(self.initial_answer.as_deref().unwrap_or(""));
        loop {
            let input = match readline(label, &initial, status)? {
                Input::Answer(input) => input,
                Input::Back => return Ok(Input::Back),
                Input::Stop => return Ok(Input::Stop),
            };
            if let Some(answer) = self.answer(&input) {
                return Ok(Input::Answer(answer));
            }
            output.line("Enter an answer or choose from the listed options.");
        }
    }

    pub(crate) fn answer(&self, input: &str) -> Option<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_needs_both_details_and_a_pending_runtime_state() {
        let mut requests = Requests::default();
        let event =
            |kind, payload| json!({"kind":"event", "event":{"type":kind, "payload":payload}});
        let state = |status| {
            event(
                "runtime-request.updated",
                json!({
                    "id":"req", "status":status, "responseCapability":{"type":"live"}
                }),
            )
        };
        let item = event(
            "turn-item.updated",
            json!({
                "type":"approval_request", "requestId":"req", "requestKind":"command", "prompt":"Check",
            }),
        );
        assert!(requests.update(&item).unwrap().is_empty());
        assert_eq!(requests.update(&state("pending")).unwrap()[0].id(), "req");
        assert!(requests.update(&state("resolved")).unwrap().is_empty());
        assert!(requests.update(&item).unwrap().is_empty());
    }
}
