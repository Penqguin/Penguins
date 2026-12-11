//! Effect RPC WebSocket frame codec and multiplexed request/subscription tracker.
//!
//! # Contract
//! - Encodes and decodes T3 Code's Effect RPC frames (`Request`, `Chunk`, `Exit`, `Ack`,
//!   `Interrupt`) carried over `/ws?orchestrationProtocol=2`.
//! - [`RpcTracker`] allocates monotonically increasing request IDs and maps active subscription
//!   request IDs back to logical keys (`shell` or `thread:<id>`) so live streaming chunks update
//!   the right snapshot and transport reconnects resubscribe cleanly (ADR-0001).

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Decoded Effect RPC wire frame.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcFrame {
    Request {
        id: String,
        tag: String,
        payload: Value,
    },
    Chunk {
        id: String,
        values: Vec<Value>,
    },
    Exit {
        id: String,
        exit: Value,
    },
    Ack {
        id: String,
    },
    Interrupt {
        id: String,
    },
    Event(Value),
    Other(Value),
}

impl RpcFrame {
    pub fn request(id: impl Into<String>, tag: impl Into<String>, payload: Value) -> Self {
        Self::Request {
            id: id.into(),
            tag: tag.into(),
            payload,
        }
    }

    pub fn encode(&self) -> Value {
        match self {
            Self::Request { id, tag, payload } => {
                json!({"_tag":"Request","id":id,"tag":tag,"payload":payload,"headers":[]})
            }
            Self::Chunk { id, values } => json!({"_tag":"Chunk","requestId":id,"values":values}),
            Self::Exit { id, exit } => json!({"_tag":"Exit","requestId":id,"exit":exit}),
            Self::Ack { id } => json!({"_tag":"Ack","requestId":id}),
            Self::Interrupt { id } => json!({"_tag":"Interrupt","requestId":id}),
            Self::Event(value) | Self::Other(value) => value.clone(),
        }
    }

    pub fn decode_many(value: &Value) -> Vec<Self> {
        frames(value).iter().map(Self::decode).collect()
    }

    pub fn decode(value: &Value) -> Self {
        let id = value["requestId"]
            .as_str()
            .or_else(|| value["id"].as_str())
            .unwrap_or_default()
            .to_owned();
        match value["_tag"].as_str() {
            Some("Request") => Self::Request {
                id,
                tag: value["tag"].as_str().unwrap_or_default().into(),
                payload: value["payload"].clone(),
            },
            Some("Chunk") => Self::Chunk {
                id,
                values: value["values"].as_array().cloned().unwrap_or_default(),
            },
            Some("Exit") => Self::Exit {
                id,
                exit: value["exit"].clone(),
            },
            Some("Ack") => Self::Ack { id },
            Some("Interrupt") => Self::Interrupt { id },
            _ if value.get("event").is_some() || value["kind"] == "event" => {
                Self::Event(value.clone())
            }
            _ => Self::Other(value.clone()),
        }
    }
}

fn frames(value: &Value) -> &[Value] {
    value
        .as_array()
        .map_or(std::slice::from_ref(value), Vec::as_slice)
}

/// Incoming update routed by [`RpcTracker::accept`].
#[derive(Clone, Debug, PartialEq)]
pub enum RpcUpdate {
    Chunk(Vec<Value>),
    Exit(Value),
    Event(Value),
}

/// Tracks in-flight Effect RPC request IDs and active stream subscriptions.
#[derive(Default, Debug)]
pub struct RpcTracker {
    next_id: u64,
    pending: BTreeSet<String>,
    subscriptions: BTreeMap<String, String>,
}

impl RpcTracker {
    pub fn begin(&mut self, tag: &str, payload: Value) -> (String, Value) {
        self.next_id += 1;
        let id = self.next_id.to_string();
        self.pending.insert(id.clone());
        (id.clone(), RpcFrame::request(id, tag, payload).encode())
    }

    pub fn subscribe(
        &mut self,
        key: impl Into<String>,
        tag: &str,
        payload: Value,
    ) -> (String, Value) {
        let (id, frame) = self.begin(tag, payload);
        if let Some(previous) = self.subscriptions.insert(key.into(), id.clone()) {
            self.pending.remove(&previous);
        }
        (id, frame)
    }

    pub fn unsubscribe(&mut self, key: &str) -> Option<String> {
        let id = self.subscriptions.remove(key)?;
        self.pending.remove(&id);
        Some(id)
    }

    /// Cancels a temporary in-flight stream request and returns the `Interrupt` wire frame.
    pub fn cancel(&mut self, id: &str) -> Value {
        self.pending.remove(id);
        self.subscriptions.retain(|_, v| v != id);
        RpcFrame::Interrupt { id: id.to_owned() }.encode()
    }

    pub fn subscription_id(&self, key: &str) -> Option<&str> {
        self.subscriptions.get(key).map(String::as_str)
    }

    pub fn key_for_id(&self, id: &str) -> Option<&str> {
        self.subscriptions
            .iter()
            .find(|(_, v)| v.as_str() == id)
            .map(|(k, _)| k.as_str())
    }

    pub fn subscription_ids(&self) -> impl Iterator<Item = (&str, &str)> {
        self.subscriptions
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.pending.contains(id)
    }

    pub fn accept(&mut self, value: &Value) -> Vec<(String, RpcUpdate)> {
        RpcFrame::decode_many(value)
            .into_iter()
            .filter_map(|frame| self.accept_frame(frame))
            .collect()
    }

    pub(super) fn accept_frame(&mut self, frame: RpcFrame) -> Option<(String, RpcUpdate)> {
        match frame {
            RpcFrame::Chunk { id, values } if self.pending.contains(&id) => {
                Some((id, RpcUpdate::Chunk(values)))
            }
            RpcFrame::Exit { id, exit } if self.pending.remove(&id) => {
                self.subscriptions.retain(|_, v| v != &id);
                Some((id, RpcUpdate::Exit(exit)))
            }
            RpcFrame::Event(event) => Some((String::new(), RpcUpdate::Event(event))),
            _ => None,
        }
    }
}
