use super::super::{FileIdentity, acquire_session_lock_for_uid, current_uid, path_metadata};
use super::dispatch::sync_env_summary;
use super::ipc::{client_loop, overlay_triage_attention, send_to_targets};
use super::{Core, HubServer, OutboundTarget};
use crate::env::{EnvEvent, EnvironmentError};
use crate::protocol::HubEvent;
use crate::tmux::layout::TmuxLayout;
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SESSION_STARTUP_GRACE: Duration = Duration::from_secs(15);
const MAX_WORKERS: usize = 128;
const MAX_ACCEPTS_PER_TICK: usize = 16;
const ENV_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SESSION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

struct SocketCleanupGuard<'a> {
    path: &'a Path,
    identity: Option<FileIdentity>,
}

impl SocketCleanupGuard<'_> {
    fn remove(&mut self) -> Result<(), String> {
        if let Some(identity) = self.identity.take()
            && socket_matches(self.path, identity)?
        {
            remove_socket(self.path)?;
        }
        Ok(())
    }
}

impl Drop for SocketCleanupGuard<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

fn owned_socket_identity(path: &Path, uid: u32) -> Result<Option<FileIdentity>, String> {
    let Some(meta) = path_metadata(path)? else {
        return Ok(None);
    };
    if !meta.file_type().is_socket() {
        return Err(format!(
            "Refusing to use non-socket path `{}`.",
            path.display()
        ));
    }
    if meta.uid() != uid {
        return Err(format!(
            "Hub socket `{}` is not owned by the current user.",
            path.display()
        ));
    }
    Ok(Some(FileIdentity::from(&meta)))
}

fn socket_matches(path: &Path, identity: FileIdentity) -> Result<bool, String> {
    Ok(path_metadata(path)?
        .is_some_and(|meta| meta.file_type().is_socket() && FileIdentity::from(&meta) == identity))
}

fn remove_socket(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path)
        .map_err(|error| format!("remove Hub socket `{}`: {error}", path.display()))
}

fn remove_stale_socket(path: &Path, uid: u32) -> Result<(), String> {
    let Some(identity) = owned_socket_identity(path, uid)? else {
        return Ok(());
    };
    match UnixStream::connect(path) {
        Ok(_) => {
            return Err(format!(
                "A listener is already running at Hub socket `{}`.",
                path.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {}
        Err(error) => return Err(format!("probe Hub socket `{}`: {error}", path.display())),
    }
    if !socket_matches(path, identity)? {
        return Err(format!(
            "Hub socket `{}` changed during stale socket inspection.",
            path.display()
        ));
    }
    remove_socket(path)
}

pub(super) fn run_server(server: &HubServer) -> Result<(), String> {
    let path = &server.socket_path;
    let uid = current_uid()?;
    let _lock = acquire_session_lock_for_uid(path, uid)?;
    remove_stale_socket(path, uid)?;
    let listener = UnixListener::bind(path).map_err(|e| format!("bind Hub socket: {e}"))?;
    let identity = owned_socket_identity(path, uid)?
        .ok_or_else(|| format!("Hub socket `{}` disappeared after bind.", path.display()))?;
    let mut socket_guard = SocketCleanupGuard {
        path,
        identity: Some(identity),
    };
    let run_result = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("protect Hub socket `{}`: {error}", path.display()))
        .and_then(|()| serve(server, &listener));
    run_result.and(socket_guard.remove())
}

fn serve(server: &HubServer, listener: &UnixListener) -> Result<(), String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let started_at = Instant::now();
    let mut session_seen_alive = false;
    let mut session_terminated = false;
    let mut last_env_poll = Instant::now();
    let mut last_session_check = Instant::now();
    let mut workers: Vec<(UnixStream, JoinHandle<()>)> = Vec::new();
    let mut run_result = Ok(());

    while !server.stopping.load(Ordering::Relaxed) {
        reap_finished_workers(&mut workers);

        let mut would_block = false;
        let mut at_worker_cap = false;
        for _ in 0..MAX_ACCEPTS_PER_TICK {
            if server.stopping.load(Ordering::Relaxed) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if server.stopping.load(Ordering::Relaxed) {
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                    reap_finished_workers(&mut workers);
                    if workers.len() >= MAX_WORKERS {
                        let _ = stream.shutdown(Shutdown::Both);
                        at_worker_cap = true;
                        break;
                    }
                    let _ = stream.set_nonblocking(false);
                    let Ok(conn) = stream.try_clone() else {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    };
                    let client_id = server.next_client_id.fetch_add(1, Ordering::Relaxed);
                    let core = server.core.clone();
                    let limits = server.transport_limits;
                    let handle = thread::spawn(move || {
                        let _ = client_loop(client_id, core, stream, limits);
                    });
                    workers.push((conn, handle));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    would_block = true;
                    break;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    run_result = Err(format!("accept Hub client: {e}"));
                    server.stopping.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }

        if run_result.is_err() {
            break;
        }

        if would_block || last_env_poll.elapsed() >= ENV_POLL_INTERVAL {
            poll_environments(&server.core);
            super::dispatch::local_cli_ops::flush_completed_local_cli_jobs(&server.core);
            last_env_poll = Instant::now();
        }

        if last_session_check.elapsed() >= SESSION_CHECK_INTERVAL {
            last_session_check = Instant::now();
            if should_stop_for_dead_session(&server.core, &mut session_seen_alive, started_at) {
                session_terminated = true;
                server.stopping.store(true, Ordering::Relaxed);
                break;
            }
        }

        if !server.stopping.load(Ordering::Relaxed) {
            if would_block {
                thread::sleep(ENV_POLL_INTERVAL);
            } else if at_worker_cap {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    if let Ok(mut core) = server.core.lock() {
        // Only emit `HubEvent::Shutdown` (which terminates panes) when the owning tmux
        // session itself ended. Orderly Hub shutdown/restart emits a reconnect notice so
        // panes remain alive, preserve drafts/pending responses, and reconnect cleanly.
        let final_event = if session_terminated {
            HubEvent::Shutdown
        } else {
            HubEvent::Notice("Penguins Hub stopped — reconnecting…".into())
        };
        send_to_targets(&mut core, &[(OutboundTarget::AllSubscribers, final_event)]);
    }
    for (conn, handle) in workers {
        // Half-close only the read side so client_loop exits its read loop, drops `tx`,
        // and joins `writer_handle`, flushing the final event before the socket closes.
        let _ = conn.shutdown(Shutdown::Read);
        let _ = handle.join();
        let _ = conn.shutdown(Shutdown::Both);
    }
    run_result
}

fn reap_finished_workers(workers: &mut Vec<(UnixStream, JoinHandle<()>)>) {
    let mut active = Vec::with_capacity(workers.len());
    for (conn, handle) in workers.drain(..) {
        if handle.is_finished() {
            let _ = handle.join();
            let _ = conn.shutdown(Shutdown::Both);
        } else {
            active.push((conn, handle));
        }
    }
    *workers = active;
}

fn should_stop_for_dead_session(
    core: &Arc<Mutex<Core>>,
    seen_alive: &mut bool,
    started_at: Instant,
) -> bool {
    let Ok(core) = core.lock() else {
        return false;
    };
    let Some(runner) = core.tmux.as_ref() else {
        return false;
    };
    let layout = TmuxLayout::new(runner, core.session.clone());
    if layout.has_session() {
        *seen_alive = true;
        false
    } else if *seen_alive {
        true
    } else {
        started_at.elapsed() >= SESSION_STARTUP_GRACE && core.subscribers.is_empty()
    }
}

fn poll_environments(core: &Arc<Mutex<Core>>) {
    let Ok(mut core) = core.lock() else {
        return;
    };
    let ids: Vec<_> = core.environments.keys().cloned().collect();
    let mut outgoing: Vec<(OutboundTarget, HubEvent)> = Vec::new();
    for env_id in ids {
        let Some(env) = core.environments.get_mut(&env_id) else {
            continue;
        };
        match env.poll_events(Duration::ZERO) {
            Ok(events) => {
                for event in events {
                    match event {
                        EnvEvent::ShellUpdated(snapshot) => {
                            core.triage.update_shell(&env_id, snapshot);
                            outgoing.push((
                                OutboundTarget::AllSidebars,
                                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                            ));
                        }
                        EnvEvent::ThreadUpdated(mut snapshot) => {
                            let meta = snapshot.meta.clone();
                            core.triage.update_thread(crate::env::ThreadShellRecord {
                                meta,
                                pending_request_ids: snapshot
                                    .pending_requests
                                    .iter()
                                    .map(|request| request.id().to_owned())
                                    .collect(),
                                queued_count: snapshot.queued_messages.len(),
                                last_run_failed: snapshot.meta.status == "failed",
                            });
                            overlay_triage_attention(&core.triage, &mut snapshot);
                            let target_env = snapshot.meta.env_id.clone();
                            let target_tid = snapshot.meta.thread_id.clone();
                            outgoing.push((
                                OutboundTarget::ThreadPanes {
                                    env_id: target_env,
                                    thread_id: target_tid,
                                },
                                HubEvent::ThreadUpdated(snapshot),
                            ));
                            outgoing.push((
                                OutboundTarget::AllSidebars,
                                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                            ));
                        }
                        EnvEvent::ConnectionChanged {
                            connected: _,
                            message,
                        } => {
                            if env_id == "local" {
                                core.local_cli.invalidate_capabilities(&env_id);
                            }
                            if let Some(message) = message {
                                outgoing.push((
                                    OutboundTarget::AllSubscribers,
                                    HubEvent::Notice(message),
                                ));
                            }
                        }
                    }
                }
            }
            Err(EnvironmentError::Auth(message)) => {
                let summary = env.summary();
                core.triage.set_environment(summary);
                outgoing.push((
                    OutboundTarget::AllSidebars,
                    HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                ));
                outgoing.push((OutboundTarget::AllSubscribers, HubEvent::Notice(message)));
            }
            Err(_) => {}
        }
        sync_env_summary(&mut core, &env_id, &mut outgoing);
    }
    send_to_targets(&mut core, &outgoing);
}
