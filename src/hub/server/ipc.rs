use super::dispatch::handle_request;
use super::{Core, OutboundTarget, Subscriber, SubscriberRole};
use crate::hub::MAX_RESPONSE_FRAME_BYTES;
use crate::protocol::{HubEvent, HubResponse, HubWireMessage, ThreadSnapshotData};
use crate::triage::TriageEngine;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex,
    mpsc::{self, SyncSender, TrySendError},
};
use std::thread;
use std::time::Duration;

const OUTBOUND_QUEUE_CAP: usize = 64;
const MAX_REQUEST_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn client_loop(
    client_id: u64,
    core: Arc<Mutex<Core>>,
    stream: UnixStream,
) -> Result<(), String> {
    let mut writer_stream = stream.try_clone().map_err(|e| e.to_string())?;
    let _ = writer_stream.set_write_timeout(Some(Duration::from_millis(250)));
    let (tx, rx) = mpsc::sync_channel::<HubWireMessage>(OUTBOUND_QUEUE_CAP);
    let writer_handle = thread::spawn(move || {
        while let Ok(message) = rx.recv() {
            let Ok(mut buf) = encode_message(&message, MAX_RESPONSE_FRAME_BYTES) else {
                continue;
            };
            buf.push(b'\n');
            if writer_stream
                .write_all(&buf)
                .and_then(|_| writer_stream.flush())
                .is_err()
            {
                // Unblock the reader thread immediately if the outbound half fails.
                let _ = writer_stream.shutdown(Shutdown::Read);
                break;
            }
        }
    });

    let mut reader = BufReader::new(stream);
    let mut result = Ok(());
    loop {
        match read_bounded_line(&mut reader, MAX_REQUEST_FRAME_BYTES) {
            Ok(None) => break,
            Ok(Some(line)) => {
                let wire: HubWireMessage = match serde_json::from_str(&line) {
                    Ok(wire) => wire,
                    Err(e) => {
                        result = Err(format!("invalid Hub request: {e}"));
                        break;
                    }
                };
                if let HubWireMessage::Request { id, request } = wire {
                    let response = handle_request(client_id, &core, request, &tx);
                    if tx.send(HubWireMessage::Response { id, response }).is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }

    unregister_subscriber(client_id, &core);
    drop(tx);
    let _ = writer_handle.join();
    result
}

fn encode_message(message: &HubWireMessage, limit: usize) -> serde_json::Result<Vec<u8>> {
    let encoded = serde_json::to_vec(message)?;
    if encoded.len() <= limit {
        return Ok(encoded);
    }
    let detail = format!("Hub update exceeded the {limit}-byte response limit.");
    let fallback = match message {
        HubWireMessage::Response { id, .. } => HubWireMessage::Response {
            id: *id,
            response: HubResponse::Error(detail),
        },
        _ => HubWireMessage::Event {
            event: HubEvent::Error(detail),
        },
    };
    serde_json::to_vec(&fallback)
}

fn read_bounded_line(
    reader: &mut BufReader<UnixStream>,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut raw = Vec::new();
    let n = reader
        .take((max_bytes + 1) as u64)
        .read_until(b'\n', &mut raw)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > max_bytes {
        return Err(format!(
            "Hub request frame exceeds maximum size ({max_bytes} bytes)."
        ));
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|e| format!("non-UTF8 Hub request: {e}"))
}

fn collect_subscriber_threads(role: &SubscriberRole, out: &mut Vec<(String, String)>) {
    if let SubscriberRole::ThreadPane {
        env_id,
        thread_id,
        side_env_id,
        side_thread_id,
        ..
    } = role
    {
        if let Some(tid) = thread_id {
            out.push((env_id.clone(), tid.clone()));
        }
        if let Some(sid) = side_thread_id {
            out.push((
                side_env_id.clone().unwrap_or_else(|| env_id.clone()),
                sid.clone(),
            ));
        }
    }
}

pub(super) fn release_unwatched_threads(core: &mut Core, candidates: Vec<(String, String)>) {
    for (env_id, tid) in candidates {
        let still_watched = core.subscribers.iter().any(|sub| match &sub.role {
            SubscriberRole::ThreadPane {
                env_id: e,
                thread_id,
                side_env_id,
                side_thread_id,
                ..
            } => {
                (e == &env_id && thread_id.as_deref() == Some(tid.as_str()))
                    || (side_env_id.as_deref().unwrap_or(e.as_str()) == env_id
                        && side_thread_id.as_deref() == Some(tid.as_str()))
            }
            SubscriberRole::Sidebar => false,
        });
        if !still_watched && let Some(env) = core.environments.get_mut(&env_id) {
            let _ = env.unsubscribe_thread(&tid);
        }
    }
}

pub(super) fn remove_subscriber_role(client_id: u64, core: &mut Core) {
    let mut removed_threads = Vec::new();
    core.subscribers.retain(|sub| {
        if sub.id == client_id {
            collect_subscriber_threads(&sub.role, &mut removed_threads);
            false
        } else {
            true
        }
    });
    release_unwatched_threads(core, removed_threads);
}

fn unregister_subscriber(client_id: u64, core: &Arc<Mutex<Core>>) {
    let Ok(mut core) = core.lock() else {
        return;
    };
    remove_subscriber_role(client_id, &mut core);
    core.client_windows.remove(&client_id);
    core.inspected_shell_jobs
        .retain(|(cid, _, _), _| *cid != client_id);
    super::dispatch::local_cli_ops::remove_client(&mut core, client_id);
}

pub(super) fn register_subscriber(
    core: &mut Core,
    client_id: u64,
    role: SubscriberRole,
    tx: &SyncSender<HubWireMessage>,
) {
    let mut displaced = Vec::new();
    if let Some(existing) = core.subscribers.iter_mut().find(|s| s.id == client_id) {
        let mut old_threads = Vec::new();
        collect_subscriber_threads(&existing.role, &mut old_threads);
        let mut new_threads = Vec::new();
        collect_subscriber_threads(&role, &mut new_threads);
        for pair in old_threads {
            if !new_threads.contains(&pair) {
                displaced.push(pair);
            }
        }
        existing.role = role;
    } else {
        core.subscribers.push(Subscriber {
            id: client_id,
            role,
            tx: tx.clone(),
        });
    }
    if !displaced.is_empty() {
        release_unwatched_threads(core, displaced);
    }
}

pub(super) fn send_to_targets(core: &mut Core, items: &[(OutboundTarget, HubEvent)]) {
    let mut dead_ids = HashSet::new();
    for (target, event) in items {
        let wire = HubWireMessage::Event {
            event: event.clone(),
        };
        for sub in core.subscribers.iter() {
            let matches = match (target, &sub.role) {
                (OutboundTarget::AllSubscribers, _) => true,
                // Deliver SidebarUpdated to both Sidebar and ThreadPane subscribers so thread
                // panes receive live Side chat siblings, unread/attention badges, and /tree updates.
                (OutboundTarget::AllSidebars, SubscriberRole::Sidebar)
                | (OutboundTarget::AllSidebars, SubscriberRole::ThreadPane { .. }) => true,
                (
                    OutboundTarget::BrowsePanes,
                    SubscriberRole::ThreadPane {
                        is_browse: true, ..
                    },
                ) => true,
                (
                    OutboundTarget::SinglePane { pane_id },
                    SubscriberRole::ThreadPane {
                        pane_id: sub_pane_id,
                        ..
                    },
                ) => sub_pane_id == pane_id,
                (OutboundTarget::Client { client_id }, _) => sub.id == *client_id,
                (
                    OutboundTarget::ThreadPanes { env_id, thread_id },
                    SubscriberRole::ThreadPane {
                        env_id: sub_env,
                        thread_id: sub_tid,
                        side_env_id: sub_senv,
                        side_thread_id: sub_sid,
                        ..
                    },
                ) => {
                    (sub_env == env_id && sub_tid.as_deref() == Some(thread_id.as_str()))
                        || (sub_senv.as_deref().unwrap_or(sub_env.as_str()) == env_id
                            && sub_sid.as_deref() == Some(thread_id.as_str()))
                }
                _ => false,
            };
            if matches {
                match sub.tx.try_send(wire.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Disconnected(_)) => {
                        dead_ids.insert(sub.id);
                    }
                    Err(TrySendError::Full(_)) => {
                        // Drop update for a stalled client rather than blocking the Hub.
                    }
                }
            }
        }
    }
    if !dead_ids.is_empty() {
        let mut removed_threads = Vec::new();
        core.subscribers.retain(|s| {
            if dead_ids.contains(&s.id) {
                collect_subscriber_threads(&s.role, &mut removed_threads);
                false
            } else {
                true
            }
        });
        release_unwatched_threads(core, removed_threads);
    }
}

pub(super) fn overlay_triage_attention(triage: &TriageEngine, snap: &mut ThreadSnapshotData) {
    if let Some(att) = triage.thread_attention(&snap.meta.env_id, &snap.meta.thread_id) {
        snap.attention = att;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_over_the_frame_limit_preserves_its_correlation_id() {
        let limit = 256;
        let message = HubWireMessage::Response {
            id: 7,
            response: HubResponse::Error("details ".repeat(limit)),
        };
        let encoded = encode_message(&message, limit).unwrap();
        assert!(encoded.len() <= limit);
        let decoded: HubWireMessage = serde_json::from_slice(&encoded).unwrap();
        assert!(
            matches!(decoded, HubWireMessage::Response { id: 7, response: HubResponse::Error(detail) } if detail.contains("response limit"))
        );
    }
}
