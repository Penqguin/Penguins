//! Unix domain socket [`HubClient`] adapter for Sidebar and Thread pane processes (ADR-0007).
//!
//! # Framing, Timeout & Reconnect Contract
//! - Speaks newline-delimited JSON [`HubWireMessage`] frames over a persistent Unix stream.
//! - Zero-duration polls (`timeout.is_zero()`) switch the socket to nonblocking mode instead of
//!   calling `set_read_timeout(Some(Duration::ZERO))` (which Rust rejects with `EINVAL`),
//!   buffering any partial bytes in `partial_line` so incomplete frames are never lost.
//! - Retains `socket_path` and last subscription request so a pane can transparently reconnect
//!   after a Hub restart without dropping in-memory state (such as a saved ADR-0003 response).
//! - While awaiting a matching `Response { id }`, interleaved asynchronous `Event` frames are
//!   queued in FIFO order for subsequent [`HubClient::poll_event`] calls.

use crate::protocol::{HubClient, HubEvent, HubRequest, HubResponse, HubWireMessage};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Synchronous Unix-socket client implementing [`HubClient`].
pub struct UnixSocketHubClient {
    socket_path: PathBuf,
    writer: UnixStream,
    reader: UnixStream,
    partial_line: Vec<u8>,
    ready_lines: VecDeque<String>,
    next_id: u64,
    queued_events: VecDeque<HubEvent>,
    disconnected: bool,
    last_subscription: Option<HubRequest>,
}

impl UnixSocketHubClient {
    /// Connects to a running Hub daemon listening at `path`.
    pub fn connect(path: &Path) -> Result<Self, String> {
        let writer =
            UnixStream::connect(path).map_err(|e| format!("connect to Penguins Hub: {e}"))?;
        let reader = writer.try_clone().map_err(|e| e.to_string())?;
        Ok(Self {
            socket_path: path.to_path_buf(),
            writer,
            reader,
            partial_line: Vec::new(),
            ready_lines: VecDeque::new(),
            next_id: 0,
            queued_events: VecDeque::new(),
            disconnected: false,
            last_subscription: None,
        })
    }

    fn reconnect(&mut self) -> Result<(), String> {
        let writer = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("reconnect to Penguins Hub: {e}"))?;
        let reader = writer.try_clone().map_err(|e| e.to_string())?;
        self.writer = writer;
        self.reader = reader;
        self.partial_line.clear();
        self.ready_lines.clear();
        self.disconnected = false;
        if let Some(sub) = self.last_subscription.clone()
            && let Ok(resp) = self.send_and_await(sub)
        {
            match resp {
                HubResponse::Thread(Some(snap)) => {
                    self.queued_events.push_back(HubEvent::ThreadUpdated(snap));
                }
                HubResponse::Sidebar(snap) => {
                    self.queued_events.push_back(HubEvent::SidebarUpdated(snap));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn drain_ready_line(&mut self) -> Option<String> {
        self.ready_lines.pop_front()
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        for &byte in bytes {
            if byte == b'\n' {
                let raw = std::mem::take(&mut self.partial_line);
                let line =
                    String::from_utf8(raw).map_err(|e| format!("non-UTF8 Hub frame: {e}"))?;
                self.ready_lines.push_back(line);
            } else {
                self.partial_line.push(byte);
            }
        }
        Ok(())
    }

    fn read_wire(&mut self, timeout: Duration) -> Result<Option<HubWireMessage>, String> {
        if let Some(line) = self.drain_ready_line() {
            return serde_json::from_str(&line)
                .map(Some)
                .map_err(|e| format!("invalid Hub frame: {e}"));
        }

        let mut buf = [0u8; 4096];
        if timeout.is_zero() {
            self.reader
                .set_nonblocking(true)
                .map_err(|e| e.to_string())?;
            let read_res = loop {
                match self.reader.read(&mut buf) {
                    Ok(0) => {
                        self.disconnected = true;
                        break Err("Penguins Hub closed the connection.".to_owned());
                    }
                    Ok(n) => {
                        self.push_bytes(&buf[..n])?;
                        if !self.ready_lines.is_empty() {
                            break Ok(true);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break Ok(false),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.disconnected = true;
                        break Err(e.to_string());
                    }
                }
            };
            let _ = self.reader.set_nonblocking(false);
            if !read_res? {
                return Ok(None);
            }
            let line = self.drain_ready_line().unwrap_or_default();
            return serde_json::from_str(&line)
                .map(Some)
                .map_err(|e| format!("invalid Hub frame: {e}"));
        }

        self.reader
            .set_nonblocking(false)
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let clamped = remaining.max(Duration::from_millis(1));
            if let Err(err) = self.reader.set_read_timeout(Some(clamped))
                && err.kind() != std::io::ErrorKind::InvalidInput
            {
                return Err(err.to_string());
            }
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    self.disconnected = true;
                    return Err("Penguins Hub closed the connection.".into());
                }
                Ok(n) => {
                    self.push_bytes(&buf[..n])?;
                    if let Some(line) = self.drain_ready_line() {
                        return serde_json::from_str(&line)
                            .map(Some)
                            .map_err(|e| format!("invalid Hub frame: {e}"));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.disconnected = true;
                    return Err(e.to_string());
                }
            }
        }
    }

    fn send_and_await(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.next_id += 1;
        let id = self.next_id;
        let wire = HubWireMessage::Request { id, request: req };
        let mut encoded = serde_json::to_vec(&wire).map_err(|e| e.to_string())?;
        encoded.push(b'\n');
        if let Err(err) = self
            .writer
            .write_all(&encoded)
            .and_then(|_| self.writer.flush())
        {
            self.disconnected = true;
            return Err(err.to_string());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for Hub response".into());
            }
            match self.read_wire(remaining)? {
                Some(HubWireMessage::Response { id: got, response }) if got == id => {
                    return Ok(response);
                }
                Some(HubWireMessage::Event { event }) => self.queued_events.push_back(event),
                Some(_) => {}
                None => return Err("timed out waiting for Hub response".into()),
            }
        }
    }
}

impl HubClient for UnixSocketHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        if matches!(
            req,
            HubRequest::SubscribeSidebar | HubRequest::SubscribeThread { .. }
        ) {
            self.last_subscription = Some(req.clone());
        }
        if self.disconnected {
            self.reconnect()?;
        }
        let res = self.send_and_await(req.clone());
        if res.is_err() && self.disconnected && !matches!(req, HubRequest::Shutdown) {
            // Reconnect once if the write failed before delivery on a stale socket;
            // do not auto-retry mutations whose reply was lost after write (ADR-0003).
            if matches!(
                req,
                HubRequest::Ping
                    | HubRequest::SubscribeSidebar
                    | HubRequest::SubscribeThread { .. }
                    | HubRequest::ListModels { .. }
                    | HubRequest::ListBranches { .. }
                    | HubRequest::ListProjects { .. }
                    | HubRequest::CheckShellJobs { .. }
            ) && self.reconnect().is_ok()
            {
                return self.send_and_await(req);
            }
        }
        res
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
        if let Some(event) = self.queued_events.pop_front() {
            return Ok(Some(event));
        }
        if self.disconnected {
            if self.reconnect().is_ok() {
                return Ok(Some(HubEvent::Notice(
                    "Reconnected to Penguins Hub.".into(),
                )));
            }
            return Err("Penguins Hub disconnected.".into());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = if timeout.is_zero() {
                Duration::ZERO
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            match self.read_wire(remaining)? {
                Some(HubWireMessage::Event { event }) => return Ok(Some(event)),
                Some(HubWireMessage::Response { .. } | HubWireMessage::Request { .. }) => {
                    if timeout.is_zero() {
                        return Ok(None);
                    }
                    continue;
                }
                None => return Ok(None),
            }
        }
    }
}
