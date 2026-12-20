use super::super::rpc::{RpcFrame, RpcUpdate};
use super::super::{EnvEvent, EnvironmentError};
use super::LocalEnvironment;
use super::decode::classify_rpc_exit;
use super::transport::{
    RPC_DEADLINE, SHELL_SUB_KEY, is_timeout, shell_subscription, thread_sub_key,
    thread_subscription, transport, write_frame,
};
use serde_json::Value;
use std::time::{Duration, Instant};
use tungstenite::Message;

enum Response {
    Unary(Vec<Value>),
    Snapshot {
        key: String,
        value: Option<Value>,
        observe_activity: bool,
    },
}

struct Waiter<'a> {
    id: &'a str,
    response: Response,
    exit: Option<Value>,
}

impl Waiter<'_> {
    fn finished(&self) -> bool {
        self.exit.is_some() || matches!(self.response, Response::Snapshot { value: Some(_), .. })
    }

    fn chunk(&mut self, items: &[Value]) -> Option<usize> {
        match &mut self.response {
            Response::Unary(values) => {
                values.extend_from_slice(items);
                None
            }
            Response::Snapshot { key, value, .. } if value.is_none() => {
                let index = items.iter().position(|item| is_snapshot_for(key, item))?;
                *value = Some(items[index].clone());
                Some(index)
            }
            Response::Snapshot { .. } => None,
        }
    }
}

pub(super) fn is_snapshot_for(key: &str, item: &Value) -> bool {
    if item["kind"] != "snapshot" {
        return false;
    }
    if key == SHELL_SUB_KEY {
        // T3 also labels repository-identity patches as snapshots. Their empty
        // thread list is not authoritative. Penguins doesn't consume identity metadata.
        if item.get("resolvedRepositoryIdentityRoots").is_some() {
            return false;
        }
        [&item["snapshot"], &item["projection"]]
            .into_iter()
            .find(|projection| projection.is_object())
            .is_some_and(|projection| {
                projection["projects"].is_array() && projection["threads"].is_array()
            })
    } else {
        let thread = &item["projection"]["thread"];
        thread["id"]
            .as_str()
            .or_else(|| thread["threadId"].as_str())
            .zip(key.strip_prefix("thread:"))
            .is_some_and(|(actual, expected)| actual == expected)
    }
}

fn classify_exit_auth_aware(exit: &Value) -> Result<(), EnvironmentError> {
    classify_rpc_exit(exit).map_err(|err| {
        if matches!(err, EnvironmentError::Auth(_))
            || crate::env::remote::is_auth_rejection(&err.to_string())
        {
            EnvironmentError::Auth(err.to_string())
        } else {
            err
        }
    })
}

impl LocalEnvironment {
    pub(super) fn rpc(
        &mut self,
        tag: &str,
        payload: Value,
    ) -> Result<Vec<Value>, EnvironmentError> {
        self.ensure_authenticated()?;
        let id = self.start_subscription(None, (tag, payload))?;
        let mut waiter = Waiter {
            id: &id,
            response: Response::Unary(Vec::new()),
            exit: None,
        };
        self.wait_for_response(tag, &mut waiter, Instant::now() + RPC_DEADLINE)?;
        let exit = waiter.exit.expect("unary completion has an Exit");
        classify_rpc_exit(&exit)?;
        let Response::Unary(mut values) = waiter.response else {
            unreachable!()
        };
        values.push(exit);
        Ok(values)
    }

    pub(super) fn snapshot_thread(
        &mut self,
        thread_id: &str,
        accept_bounded_snapshot: bool,
        keep_subscribed: bool,
    ) -> Result<Value, EnvironmentError> {
        let key = thread_sub_key(thread_id);
        self.subscribe_and_read_snapshot(
            keep_subscribed.then_some(key.as_str()),
            thread_subscription(thread_id, accept_bounded_snapshot),
            accept_bounded_snapshot && !keep_subscribed,
        )
    }

    /// A temporary stream is released after its snapshot. A durable snapshot is also
    /// installed in the live cache in wire order with the updates that follow it.
    pub(super) fn subscribe_and_read_snapshot(
        &mut self,
        durable_key: Option<&str>,
        (tag, payload): (&str, Value),
        observe_activity: bool,
    ) -> Result<Value, EnvironmentError> {
        self.ensure_authenticated()?;
        if let Some(key) = durable_key {
            self.retried_subscriptions.remove(key);
            if let Some(old_id) = self.tracker.unsubscribe(key) {
                self.write_request(RpcFrame::Interrupt { id: old_id }.encode())?;
            }
        }
        let key = durable_key.map_or_else(
            || thread_sub_key(payload["threadId"].as_str().unwrap_or_default()),
            str::to_owned,
        );
        let id = self.start_subscription(durable_key, (tag, payload))?;
        let mut waiter = Waiter {
            id: &id,
            response: Response::Snapshot {
                key,
                value: None,
                observe_activity,
            },
            exit: None,
        };
        self.wait_for_response(tag, &mut waiter, Instant::now() + RPC_DEADLINE)?;
        if let Some(exit) = waiter.exit {
            classify_exit_auth_aware(&exit)?;
        }
        if let Response::Snapshot {
            value: Some(snapshot),
            ..
        } = waiter.response
        {
            if durable_key.is_none() {
                self.cancel_request(&id);
            }
            return Ok(snapshot);
        }
        Err(EnvironmentError::Unconfirmed(format!(
            "`{tag}` ended before emitting a snapshot."
        )))
    }

    pub(super) fn start_subscription(
        &mut self,
        key: Option<&str>,
        (tag, payload): (&str, Value),
    ) -> Result<String, EnvironmentError> {
        let (id, frame) = match key {
            Some(key) => self.tracker.subscribe(key, tag, payload),
            None => self.tracker.begin(tag, payload),
        };
        self.write_request(frame)?;
        Ok(id)
    }

    fn write_request(&mut self, frame: Value) -> Result<(), EnvironmentError> {
        write_frame(&mut self.socket, frame).inspect_err(|_| {
            self.socket_write_failed = true;
            self.mark_disconnected();
        })
    }

    fn cancel_request(&mut self, id: &str) {
        if self.tracker.is_pending(id) {
            let frame = self.tracker.cancel(id);
            let _ = self.write_request(frame);
        }
    }

    fn wait_for_response(
        &mut self,
        tag: &str,
        waiter: &mut Waiter<'_>,
        deadline: Instant,
    ) -> Result<(), EnvironmentError> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // A caller can stop waiting without giving up its durable watch.
                if self.tracker.key_for_id(waiter.id).is_none() {
                    self.cancel_request(waiter.id);
                }
                return Err(EnvironmentError::Unconfirmed(format!(
                    "Timed out waiting for T3 RPC `{tag}`."
                )));
            }
            let result = self.read_response_batch(remaining, waiter);
            if let Err(EnvironmentError::Auth(msg)) = result {
                return Err(EnvironmentError::Auth(msg));
            }
            if waiter.finished() {
                // An acknowledged command or received snapshot survives unrelated write errors
                // during the same batch. Transport state has already been marked disconnected.
                return Ok(());
            }
            result.map_err(|err| {
                EnvironmentError::Unconfirmed(format!(
                    "The T3 connection failed while waiting for `{tag}`: {err}"
                ))
            })?;
        }
    }

    fn read_response_batch(
        &mut self,
        remaining: Duration,
        waiter: &mut Waiter<'_>,
    ) -> Result<(), EnvironmentError> {
        let tcp = self.socket.get_ref();
        let timeout = remaining.clamp(Duration::from_millis(1), Duration::from_millis(250));
        tcp.set_nonblocking(false)
            .and_then(|()| tcp.set_read_timeout(Some(timeout)))
            .map_err(|err| {
                self.mark_disconnected();
                transport(err)
            })?;
        match self.socket.read() {
            Ok(Message::Text(text)) => self.receive_batch(&text, Some(waiter)),
            Ok(_) => Ok(()),
            Err(tungstenite::Error::Io(err)) if is_timeout(&err) => Ok(()),
            Err(err) => {
                self.mark_disconnected();
                Err(transport(err))
            }
        }
    }

    pub(super) fn receive_poll_batch(&mut self, text: &str) -> Result<(), EnvironmentError> {
        self.receive_batch(text, None)
    }

    fn receive_batch(
        &mut self,
        text: &str,
        mut waiter: Option<&mut Waiter<'_>>,
    ) -> Result<(), EnvironmentError> {
        let value = serde_json::from_str(text).map_err(|err| {
            self.mark_disconnected();
            transport(err)
        })?;
        let mut ack_error = None;
        let mut auth_error = None;
        let mut recover = Vec::new();
        for frame in RpcFrame::decode_many(&value) {
            // Read attribution before accepting an Exit, which retires its request ID.
            let key = match &frame {
                RpcFrame::Chunk { id, .. } | RpcFrame::Exit { id, .. } => {
                    self.tracker.key_for_id(id).map(str::to_owned)
                }
                _ => None,
            };
            let Some((id, update)) = self.tracker.accept_frame(frame) else {
                continue;
            };
            let waiting = waiter.as_deref_mut().filter(|waiter| waiter.id == id);
            match update {
                RpcUpdate::Chunk(items) => {
                    if ack_error.is_none() {
                        ack_error =
                            write_frame(&mut self.socket, RpcFrame::Ack { id }.encode()).err();
                    }
                    let snapshot_index = waiting.and_then(|waiter| {
                        let index = waiter.chunk(&items)?;
                        if matches!(
                            waiter.response,
                            Response::Snapshot {
                                observe_activity: true,
                                ..
                            }
                        ) {
                            self.observe_temporary_snapshot(&items[index]);
                        }
                        Some(index)
                    });
                    if let Some(key) = key {
                        for (index, item) in items.iter().enumerate() {
                            self.ingest_stream_item(
                                Some(&key),
                                item,
                                snapshot_index != Some(index),
                            );
                        }
                    }
                }
                RpcUpdate::Exit(exit) => {
                    let is_auth_exit = if key.is_some()
                        && let Err(EnvironmentError::Auth(msg)) = classify_exit_auth_aware(&exit)
                    {
                        auth_error.get_or_insert(EnvironmentError::Auth(msg));
                        true
                    } else {
                        false
                    };
                    if let Some(waiting) = waiting {
                        waiting.exit = Some(exit);
                    }
                    if !is_auth_exit
                        && let Some(key) = key
                        && self.stream_exited(&key)
                    {
                        recover.push(key);
                    }
                }
                RpcUpdate::Event(event) => self.ingest_stream_item(None, &event, true),
            }
        }
        if ack_error.is_some() {
            self.socket_write_failed = true;
        }
        if let Some(err) = auth_error {
            self.mark_disconnected();
            return Err(err);
        }
        if let Some(err) = ack_error {
            self.mark_disconnected();
            return Err(err);
        }
        for key in recover {
            let request = match key.strip_prefix("thread:") {
                Some(thread_id) => thread_subscription(thread_id, true),
                None => shell_subscription(),
            };
            self.start_subscription(Some(&key), request)?;
        }
        Ok(())
    }

    fn stream_exited(&mut self, key: &str) -> bool {
        if let Some(thread_id) = key.strip_prefix("thread:") {
            if !self.tracked_threads.contains(thread_id) {
                return false;
            }
            self.drop_thread_snapshot(thread_id);
            if let Some(activity) = self.thread_activity.get_mut(thread_id) {
                activity.busy = None;
            }
        } else if key == SHELL_SUB_KEY && self.shell_subscribed {
            self.invalidate_thread_activity();
        } else {
            return false;
        }
        if self.retried_subscriptions.insert(key.to_owned()) {
            return true;
        }
        self.pending_events.push(EnvEvent::ConnectionChanged {
            connected: true,
            message: Some(format!(
                "Live T3 updates for {key} ended after restarting the subscription."
            )),
        });
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Environment;
    use serde_json::json;
    use std::net::TcpListener;
    use tungstenite::accept;

    #[test]
    fn empty_shell_is_authoritative_unless_it_only_resolves_repository_identity() {
        let mut item = json!({"kind":"snapshot","snapshot":{"projects":[],"threads":[]}});
        assert!(is_snapshot_for(SHELL_SUB_KEY, &item));
        item["resolvedRepositoryIdentityRoots"] = json!(["/repo"]);
        assert!(!is_snapshot_for(SHELL_SUB_KEY, &item));
    }

    #[test]
    fn a_snapshot_wait_deadline_leaves_the_durable_stream_live() {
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
            let late_snapshot = json!({
                "_tag": "Chunk", "requestId": request["id"], "values": [{
                    "kind": "snapshot", "snapshot": {
                        "projects": [{"id": "p", "title": "Late project", "workspaceRoot": "/work"}],
                        "threads": []
                    }
                }]
            });
            socket
                .send(Message::Text(late_snapshot.to_string().into()))
                .unwrap();
            let reply = socket.read().unwrap();
            let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            assert_eq!(reply, json!({"_tag": "Ack", "requestId": request["id"]}));
        });

        let mut env = LocalEnvironment::connect_to("local", "Local", origin, "token").unwrap();
        env.shell_subscribed = true;
        let id = env
            .start_subscription(Some(SHELL_SUB_KEY), shell_subscription())
            .unwrap();
        let mut waiter = Waiter {
            id: &id,
            response: Response::Snapshot {
                key: SHELL_SUB_KEY.to_owned(),
                value: None,
                observe_activity: false,
            },
            exit: None,
        };
        assert!(matches!(
            env.wait_for_response("orchestration.subscribeShell", &mut waiter, Instant::now()),
            Err(EnvironmentError::Unconfirmed(_))
        ));
        assert!(matches!(
            &env.poll_events(Duration::from_secs(2)).unwrap()[..],
            [EnvEvent::ShellUpdated(snapshot)] if snapshot.projects[0].id == "p"
        ));
        server.join().unwrap();
    }
}
