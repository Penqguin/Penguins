use super::super::{EnvEvent, EnvironmentError, ShellSnapshot};
use super::decode::{parse_shell, parse_shell_thread, parse_thread, value_to_project};
use super::exchange::is_snapshot_for;
use super::transport::{SHELL_SUB_KEY, is_timeout, transport};
use super::{LocalEnvironment, ThreadActivity};
use crate::protocol::*;
use crate::requests::Requests;
use serde_json::Value;
use std::time::Duration;
use tungstenite::Message;

impl LocalEnvironment {
    pub(super) fn poll_events_inner(
        &mut self,
        timeout: Duration,
    ) -> Result<Vec<EnvEvent>, EnvironmentError> {
        if self.revoked {
            return Err(EnvironmentError::Auth(
                "Remote credentials expired or revoked.".into(),
            ));
        }
        if !self.pending_events.is_empty() {
            return Ok(std::mem::take(&mut self.pending_events));
        }
        if !self.connected {
            if self.kind == EnvironmentKind::Remote && timeout.is_zero() {
                // Never run synchronous remote reconnect I/O while Hub holds its shared Core lock.
                return Ok(Vec::new());
            }
            self.reconnect()?;
            return Ok(std::mem::take(&mut self.pending_events));
        }

        let read_result = if timeout.is_zero() {
            if let Err(err) = self.socket.get_ref().set_nonblocking(true) {
                self.mark_disconnected();
                return Err(transport(err));
            }
            let res = self.socket.read();
            let _ = self.socket.get_ref().set_nonblocking(false);
            res
        } else {
            if let Err(err) = self.socket.get_ref().set_nonblocking(false) {
                self.mark_disconnected();
                return Err(transport(err));
            }
            let clamped = timeout.max(Duration::from_millis(1));
            if let Err(err) = self.socket.get_ref().set_read_timeout(Some(clamped)) {
                self.mark_disconnected();
                return Err(transport(err));
            }
            self.socket.read()
        };

        let msg = match read_result {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {
                return Ok(Vec::new());
            }
            Err(e) => {
                self.mark_disconnected();
                if matches!(
                    e,
                    tungstenite::Error::ConnectionClosed
                        | tungstenite::Error::AlreadyClosed
                        | tungstenite::Error::Io(_)
                ) {
                    if self.kind == EnvironmentKind::Remote && timeout.is_zero() {
                        return Ok(Vec::new());
                    }
                    self.reconnect()?;
                    return Ok(std::mem::take(&mut self.pending_events));
                }
                return Err(transport(e));
            }
        };

        match msg {
            Message::Text(text) => {
                if self.kind == EnvironmentKind::Remote && timeout.is_zero() {
                    if let Err(err) = self.socket.get_ref().set_nonblocking(true) {
                        self.mark_disconnected();
                        return Err(transport(err));
                    }
                    let res = self.receive_poll_batch(&text);
                    if res.is_ok() {
                        let _ = self.socket.get_ref().set_nonblocking(false);
                    }
                    res?;
                } else {
                    self.receive_poll_batch(&text)?;
                }
                Ok(std::mem::take(&mut self.pending_events))
            }
            Message::Close(_) => {
                self.mark_disconnected();
                if self.kind == EnvironmentKind::Remote && timeout.is_zero() {
                    return Ok(Vec::new());
                }
                self.reconnect()?;
                Ok(std::mem::take(&mut self.pending_events))
            }
            _ => Ok(Vec::new()),
        }
    }

    pub(super) fn ingest_stream_item(
        &mut self,
        sub_key: Option<&str>,
        item: &Value,
        publish_snapshot: bool,
    ) {
        let kind = item["kind"].as_str().unwrap_or_default();
        match kind {
            "snapshot" => {
                let Some(key) = sub_key.filter(|key| is_snapshot_for(key, item)) else {
                    return;
                };
                if let Some(thread_id) = key.strip_prefix("thread:") {
                    if self.tracked_threads.contains(thread_id)
                        && let Ok(parsed) = parse_thread(&self.id, item, self.shell.as_ref())
                    {
                        self.observe_thread(&parsed.meta);
                        let mut tracker = Requests::default();
                        let _ = tracker.update(item);
                        self.request_trackers.insert(thread_id.to_owned(), tracker);
                        if publish_snapshot {
                            self.pending_events
                                .push(EnvEvent::ThreadUpdated(parsed.clone()));
                        }
                        self.thread_cache.insert(thread_id.to_owned(), parsed);
                    }
                } else if let Ok(shell) = parse_shell(&self.id, item) {
                    self.invalidate_thread_activity();
                    for record in &shell.threads {
                        self.observe_thread(&record.meta);
                    }
                    if publish_snapshot {
                        self.pending_events
                            .push(EnvEvent::ShellUpdated(shell.clone()));
                    }
                    self.shell = Some(shell);
                }
            }
            _ if sub_key.is_some_and(|key| key != SHELL_SUB_KEY)
                && !matches!(kind, "event" | "") => {}
            "project.updated" => {
                if let Some(project) = value_to_project(&item["project"]) {
                    let shell = self.shell.get_or_insert_with(ShellSnapshot::default);
                    if let Some(slot) = shell.projects.iter_mut().find(|p| p.id == project.id) {
                        *slot = project;
                    } else {
                        shell.projects.push(project);
                    }
                    self.pending_events
                        .push(EnvEvent::ShellUpdated(shell.clone()));
                }
            }
            "project.removed" => {
                if let Some(pid) = item["projectId"].as_str() {
                    self.thread_activity
                        .retain(|_, activity| activity.project_id != pid);
                    if let Some(shell) = self.shell.as_mut() {
                        shell.projects.retain(|p| p.id != pid);
                        shell.threads.retain(|t| t.meta.project_id != pid);
                        self.pending_events
                            .push(EnvEvent::ShellUpdated(shell.clone()));
                    }
                }
            }
            "thread.updated" if item["thread"].is_object() => {
                let record = parse_shell_thread(&self.id, &item["thread"]);
                let archived = item["location"].as_str() == Some("archive");
                self.observe_thread(&record.meta);
                let shell = self.shell.get_or_insert_with(ShellSnapshot::default);
                if archived {
                    shell
                        .threads
                        .retain(|t| t.meta.thread_id != record.meta.thread_id);
                } else if let Some(slot) = shell
                    .threads
                    .iter_mut()
                    .find(|t| t.meta.thread_id == record.meta.thread_id)
                {
                    *slot = record;
                } else {
                    shell.threads.push(record);
                }
                self.pending_events
                    .push(EnvEvent::ShellUpdated(shell.clone()));
            }
            "thread.removed" => {
                if let Some(tid) = item["threadId"].as_str() {
                    self.thread_activity.remove(tid);
                    self.drop_thread_snapshot(tid);
                    if let Some(shell) = self.shell.as_mut() {
                        shell.threads.retain(|t| t.meta.thread_id != tid);
                        self.pending_events
                            .push(EnvEvent::ShellUpdated(shell.clone()));
                    }
                }
            }
            "event" | "" if item.get("event").is_some() => {
                self.apply_incremental_thread_event(sub_key, item);
            }
            _ => {}
        }
    }

    fn apply_incremental_thread_event(&mut self, sub_key: Option<&str>, item: &Value) {
        let ev = &item["event"];
        let ev_type = ev["type"].as_str().unwrap_or_default();
        let payload = &ev["payload"];
        let thread_id = payload["threadId"]
            .as_str()
            .or_else(|| sub_key.and_then(|k| k.strip_prefix("thread:")))
            .unwrap_or_default();
        if thread_id.is_empty()
            || sub_key
                .and_then(|key| key.strip_prefix("thread:"))
                .is_some_and(|key_thread_id| key_thread_id != thread_id)
        {
            return;
        }
        let Some(cached) = self.thread_cache.get_mut(thread_id) else {
            return;
        };
        let mut changed = false;
        match ev_type {
            "message.updated" => {
                if let Some(id) = payload["id"].as_str()
                    && let Some(role) = payload["role"].as_str()
                {
                    let msg = TranscriptMessage {
                        id: id.to_owned(),
                        role: role.to_owned(),
                        text: payload["text"].as_str().unwrap_or_default().to_owned(),
                        run_id: payload["runId"].as_str().map(str::to_owned),
                        streaming: payload["streaming"] == true,
                    };
                    if msg.role == "user"
                        && let Some(rid) = msg.run_id.as_deref()
                        && let Some(queued) =
                            cached.queued_messages.iter_mut().find(|q| q.id == rid)
                        && queued.text != msg.text
                    {
                        queued.text = msg.text.clone();
                        changed = true;
                    }
                    if let Some(slot) = cached.messages.iter_mut().find(|m| m.id == msg.id) {
                        if *slot != msg {
                            *slot = msg;
                            changed = true;
                        }
                    } else {
                        cached.messages.push(msg);
                        changed = true;
                    }
                }
            }
            "run.created" | "run.updated" => {
                let status = payload["status"].as_str().unwrap_or_default();
                let run_id = payload["id"].as_str().map(str::to_owned);
                if matches!(status, "preparing" | "starting" | "running" | "waiting") {
                    if let Some(rid) = &run_id {
                        cached.queued_messages.retain(|q| q.id != *rid);
                    }
                    cached.meta.active_run_id = run_id.or(cached.meta.active_run_id.clone());
                    cached.meta.status = status.to_owned();
                    changed = true;
                } else if matches!(status, "queued" | "held") {
                    // Never clobber the active running turn with a queued follow-up run.
                    if let Some(rid) = run_id {
                        let resolved_text = payload["userMessageId"]
                            .as_str()
                            .and_then(|mid| cached.messages.iter().find(|m| m.id == mid))
                            .or_else(|| {
                                cached
                                    .messages
                                    .iter()
                                    .find(|m| m.run_id.as_deref() == Some(&rid) && m.role == "user")
                            })
                            .map(|m| m.text.clone())
                            .or_else(|| payload["text"].as_str().map(str::to_owned));
                        let held = payload["queueHeld"] == true || status == "held";
                        if let Some(slot) = cached.queued_messages.iter_mut().find(|q| q.id == rid)
                        {
                            if let Some(text) = resolved_text {
                                slot.text = text;
                            }
                            slot.held = held;
                        } else {
                            cached.queued_messages.push(QueuedMessage {
                                id: rid,
                                text: resolved_text.unwrap_or_default(),
                                held,
                            });
                        }
                        changed = true;
                    }
                } else if !status.is_empty() {
                    if let Some(rid) = &run_id {
                        cached.queued_messages.retain(|q| q.id != *rid);
                        if cached.meta.active_run_id.as_deref() == Some(rid.as_str()) {
                            cached.meta.active_run_id = None;
                            cached.meta.status = status.to_owned();
                        } else if cached.meta.active_run_id.is_none() {
                            cached.meta.status = status.to_owned();
                        }
                    } else if cached.meta.active_run_id.is_none() {
                        cached.meta.status = status.to_owned();
                    }
                    changed = true;
                }
            }
            "runtime-request.updated" | "turn-item.updated" => {
                let tracker = self
                    .request_trackers
                    .entry(thread_id.to_owned())
                    .or_default();
                if let Some(reqs) = tracker.update(item) {
                    cached.pending_requests = reqs;
                    changed = true;
                }
                if ev_type == "turn-item.updated"
                    && let Ok(entry) = serde_json::from_value::<ActivityEntry>(payload.clone())
                {
                    if let Some(slot) = cached.activity.iter_mut().find(|a| a.id == entry.id) {
                        *slot = entry;
                    } else {
                        cached.activity.push(entry);
                    }
                    changed = true;
                }
            }
            "thread.metadata.updated" | "thread.updated" => {
                if let Some(title) = payload["title"].as_str() {
                    cached.meta.title = title.to_owned();
                    changed = true;
                }
                if let Some(mode) = payload["runtimeMode"].as_str() {
                    cached.meta.runtime_mode = RuntimeMode::from_t3_str(mode);
                    changed = true;
                }
                if let Some(mode) = payload["interactionMode"].as_str() {
                    cached.meta.interaction_mode = InteractionMode::from_t3_str(mode);
                    changed = true;
                }
            }
            _ => {}
        }
        if changed {
            cached.attention.queued_count = cached.queued_messages.len();
            cached.attention.state = if !cached.pending_requests.is_empty() {
                AttentionState::Blocked
            } else if cached.meta.status == "failed" {
                AttentionState::Failed
            } else if meta_is_working(&cached.meta) {
                AttentionState::Working
            } else {
                AttentionState::Idle
            };
            let snapshot = cached.clone();
            self.observe_thread(&snapshot.meta);
            self.pending_events.push(EnvEvent::ThreadUpdated(snapshot));
        }
    }

    pub(super) fn drop_thread_snapshot(&mut self, thread_id: &str) {
        self.thread_cache.remove(thread_id);
        self.request_trackers.remove(thread_id);
    }

    pub(super) fn invalidate_thread_activity(&mut self) {
        for activity in self.thread_activity.values_mut() {
            activity.busy = None;
        }
    }

    pub(super) fn reset_stream_state(&mut self) {
        self.retried_subscriptions.clear();
        self.thread_cache.clear();
        self.request_trackers.clear();
        self.invalidate_thread_activity();
    }

    fn observe_thread(&mut self, meta: &ThreadMeta) {
        if !meta.thread_id.is_empty() {
            self.thread_activity.insert(
                meta.thread_id.clone(),
                ThreadActivity {
                    project_id: meta.project_id.clone(),
                    busy: Some(thread_is_active(meta)),
                },
            );
        }
    }

    pub(super) fn observe_temporary_snapshot(&mut self, item: &Value) {
        if let Ok(snapshot) = parse_thread(&self.id, item, self.shell.as_ref()) {
            self.observe_thread(&snapshot.meta);
        }
    }

    pub(super) fn thread_is_busy(&mut self, thread_id: &str) -> Result<bool, EnvironmentError> {
        if let Some(snapshot) = self.thread_cache.get(thread_id) {
            return Ok(thread_is_active(&snapshot.meta));
        }
        match self.thread_activity.get(thread_id) {
            Some(ThreadActivity {
                busy: Some(busy), ..
            }) => return Ok(*busy),
            // A new thread can use direct dispatch. A previously observed or currently
            // watched thread needs a fresh answer when its activity became unknown.
            None if !self.tracked_threads.contains(thread_id) => return Ok(false),
            _ => {}
        }
        self.snapshot_thread(thread_id, true, false)
            .map_err(|err| {
                EnvironmentError::Unavailable(format!(
                    "Disconnected before writing message for {thread_id}. The message was never sent: {err}"
                ))
            })?;
        self.thread_activity
            .get(thread_id)
            .and_then(|activity| activity.busy)
            .ok_or_else(|| {
                EnvironmentError::Unavailable(format!(
                    "T3 activity for {thread_id} changed during the snapshot check. The message was never sent."
                ))
            })
    }
}

fn meta_is_working(meta: &ThreadMeta) -> bool {
    meta.active_run_id.is_some()
}

fn thread_is_active(meta: &ThreadMeta) -> bool {
    meta_is_working(meta)
        || matches!(
            meta.status.as_str(),
            "preparing" | "starting" | "running" | "waiting"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Environment;
    use serde_json::json;
    use std::net::TcpListener;
    use tungstenite::accept;

    #[test]
    fn last_unwatch_evicts_transcript_and_request_state() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = accept(stream).unwrap();
            let request = socket.read().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            let update = json!({"_tag": "Chunk", "requestId": request["id"], "values": [{
                "kind": "snapshot", "projection": {
                    "thread": {"id": "watched"},
                    "messages": [{"id": "m", "role": "assistant", "text": "transcript"}],
                    "runtimeRequests": [{
                        "id": "req", "status": "pending", "responseCapability": {"type": "live"}
                    }],
                    "turnItems": []
                }
            }]});
            socket
                .send(Message::Text(update.to_string().into()))
                .unwrap();
            for tag in ["Ack", "Interrupt"] {
                let received = socket.read().unwrap();
                let message: Value = serde_json::from_str(received.to_text().unwrap()).unwrap();
                assert_eq!(message["_tag"], tag);
                assert_eq!(message["requestId"], request["id"]);
            }
        });

        let mut env = LocalEnvironment::connect_to("local", "Local", origin, "token").unwrap();
        env.subscribe_thread("watched").unwrap();
        assert!(matches!(
            &env.poll_events(Duration::from_secs(2)).unwrap()[..],
            [EnvEvent::ThreadUpdated(snapshot)] if snapshot.messages[0].text == "transcript"
        ));
        assert!(env.thread_cache.contains_key("watched"));
        assert!(env.request_trackers.contains_key("watched"));

        env.unsubscribe_thread("watched").unwrap();
        assert!(!env.thread_cache.contains_key("watched"));
        assert!(!env.request_trackers.contains_key("watched"));
        assert!(env.thread_activity.contains_key("watched"));
        server.join().unwrap();
    }
}
