//! Unix domain socket [`HubClient`] adapter for Sidebar and Thread pane processes (ADR-0007).
//!
//! # Framing, Timeout & Reconnect Contract
//! - Speaks newline-delimited JSON [`HubWireMessage`] frames over a persistent Unix stream,
//!   bounding incoming lines at `MAX_RESPONSE_FRAME_BYTES` (16 MiB).
//! - Zero-duration polls (`timeout.is_zero()`) switch the socket to nonblocking mode,
//!   buffering partial bytes in `partial_line` and restoring blocking mode after the read.
//! - Retains `socket_path` and last subscription request so a pane can transparently reconnect
//!   after a Hub restart without dropping in-memory state (such as a saved ADR-0003 response).
//! - While awaiting a matching `Response { id }`, interleaved asynchronous `Event` frames are
//!   queued in FIFO order for subsequent [`HubClient::poll_event`] calls.

use super::is_browse_pane;
use super::transport::{ChunkAssembler, ChunkStep, TransportLimits, encode_request_frames};
use crate::protocol::{
    HubClient, HubEvent, HubRequest, HubResponse, HubWireMessage, TransportChunk,
    TransportChunkKind,
};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::Shutdown;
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
    last_side_subscription: Option<HubRequest>,
    last_window_binding: Option<HubRequest>,
    transport_limits: TransportLimits,
    response_assembler: ChunkAssembler,
    event_assembler: ChunkAssembler,
}

impl UnixSocketHubClient {
    /// Connects to a running Hub daemon listening at `path`.
    pub fn connect(path: &Path) -> Result<Self, String> {
        let writer =
            UnixStream::connect(path).map_err(|e| format!("connect to Penguins Hub: {e}"))?;
        let reader = writer.try_clone().map_err(|e| e.to_string())?;
        let transport_limits = TransportLimits::default();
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
            last_side_subscription: None,
            last_window_binding: None,
            response_assembler: ChunkAssembler::new_response(&transport_limits),
            event_assembler: ChunkAssembler::new_event(&transport_limits),
            transport_limits,
        })
    }

    /// Overrides the bounded chunked wire transport limits enforced by this client.
    pub fn with_transport_limits(mut self, limits: TransportLimits) -> Self {
        self.transport_limits = limits;
        self.response_assembler = ChunkAssembler::new_response(&limits);
        self.event_assembler = ChunkAssembler::new_event(&limits);
        self
    }

    fn reset_broken_stream(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
        self.partial_line = Vec::new();
        self.ready_lines.clear();
        self.response_assembler.clear();
        self.event_assembler.clear();
        self.disconnected = true;
    }

    fn reconnect(&mut self) -> Result<(), String> {
        let writer = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("reconnect to Penguins Hub: {e}"))?;
        let reader = writer.try_clone().map_err(|e| e.to_string())?;
        self.writer = writer;
        self.reader = reader;
        self.partial_line = Vec::new();
        self.ready_lines.clear();
        self.response_assembler.clear();
        self.event_assembler.clear();
        self.disconnected = false;
        if let Some(binding) = self.last_window_binding.clone() {
            match self.send_and_await(binding) {
                Ok(HubResponse::Error(err)) | Err(err) => {
                    self.reset_broken_stream();
                    return Err(format!("Restore Penguins Hub window binding: {err}"));
                }
                Ok(_) => {}
            }
        }
        if let Some(sub) = self.last_subscription.clone() {
            let sidebar = matches!(sub, HubRequest::SubscribeSidebar);
            let review = matches!(sub, HubRequest::SubscribeReview { .. });
            let browse = matches!(&sub, HubRequest::SubscribeThread { pane_id, .. } if is_browse_pane(pane_id));
            let replay = match self.send_and_await(sub) {
                Ok(HubResponse::Sidebar(snap)) if sidebar => {
                    Ok(Some(HubEvent::SidebarUpdated(snap)))
                }
                Ok(HubResponse::Ok) if review => Ok(None),
                Ok(HubResponse::Thread(snap)) if !sidebar && !review => {
                    Ok(snap.map(HubEvent::ThreadUpdated))
                }
                // The Hub keeps a failed Browse subscription registered for Sidebar switches.
                Ok(HubResponse::Error(err)) if browse => Ok(Some(HubEvent::Error(err))),
                Ok(HubResponse::Error(err)) | Err(err) => Err(err),
                Ok(_) => Err("Unexpected Hub subscription response.".into()),
            };
            match replay {
                Ok(Some(event)) => self.queued_events.push_back(event),
                Ok(None) => {}
                Err(err) => {
                    self.reset_broken_stream();
                    return Err(format!("Restore Penguins Hub subscription: {err}"));
                }
            }
        }
        if let Some(side_sub) = self.last_side_subscription.clone() {
            match self.send_and_await(side_sub) {
                Ok(HubResponse::Thread(Some(snap))) => {
                    self.queued_events.push_back(HubEvent::ThreadUpdated(snap));
                }
                Ok(HubResponse::Thread(None)) => {}
                Ok(HubResponse::Error(err)) | Err(err) => {
                    self.reset_broken_stream();
                    return Err(format!(
                        "Restore Penguins Hub side chat subscription: {err}"
                    ));
                }
                Ok(_) => {
                    self.reset_broken_stream();
                    return Err(
                        "Restore Penguins Hub side chat subscription: Unexpected Hub subscription response."
                            .into(),
                    );
                }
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
                let line = match String::from_utf8(raw) {
                    Ok(line) => line,
                    Err(e) => {
                        self.reset_broken_stream();
                        return Err(format!("non-UTF8 Hub frame: {e}"));
                    }
                };
                self.ready_lines.push_back(line);
            } else {
                if self.partial_line.len() >= self.transport_limits.response_frame_limit {
                    let limit = self.transport_limits.response_frame_limit;
                    self.reset_broken_stream();
                    return Err(format!("Hub frame exceeds maximum size ({limit} bytes)."));
                }
                self.partial_line.push(byte);
            }
        }
        Ok(())
    }

    fn parse_wire_line(&mut self, line: &str) -> Result<HubWireMessage, String> {
        serde_json::from_str(line).map_err(|e| {
            self.reset_broken_stream();
            format!("invalid Hub frame: {e}")
        })
    }

    fn read_wire(&mut self, timeout: Duration) -> Result<Option<HubWireMessage>, String> {
        if let Some(line) = self.drain_ready_line() {
            return self.parse_wire_line(&line).map(Some);
        }

        let mut buf = [0u8; 4096];
        if timeout.is_zero() {
            self.reader
                .set_nonblocking(true)
                .map_err(|e| e.to_string())?;
            let read_res = loop {
                match self.reader.read(&mut buf) {
                    Ok(0) => {
                        self.reset_broken_stream();
                        break Err("Penguins Hub closed the connection.".to_owned());
                    }
                    Ok(n) => {
                        if let Err(err) = self.push_bytes(&buf[..n]) {
                            break Err(err);
                        }
                        if let Some(line) = self.drain_ready_line() {
                            break Ok(Some(line));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break Ok(None),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.reset_broken_stream();
                        break Err(e.to_string());
                    }
                }
            };
            let _ = self.reader.set_nonblocking(false);
            return match read_res? {
                Some(line) => self.parse_wire_line(&line).map(Some),
                None => Ok(None),
            };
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
                    self.reset_broken_stream();
                    return Err("Penguins Hub closed the connection.".into());
                }
                Ok(n) => {
                    self.push_bytes(&buf[..n])?;
                    if let Some(line) = self.drain_ready_line() {
                        return self.parse_wire_line(&line).map(Some);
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
                    self.reset_broken_stream();
                    return Err(e.to_string());
                }
            }
        }
    }

    fn handle_chunk_during_await(
        &mut self,
        expected_id: u64,
        chunk: TransportChunk,
    ) -> Result<Option<HubResponse>, String> {
        match chunk.chunk_kind {
            TransportChunkKind::Response => {
                if chunk.id != expected_id {
                    return Ok(None);
                }
                match self.response_assembler.push(chunk) {
                    Ok(ChunkStep::Pending | ChunkStep::IgnoredAborted) => Ok(None),
                    Ok(ChunkStep::Complete { payload, .. }) => {
                        serde_json::from_slice(&payload).map(Some).map_err(|e| {
                            self.reset_broken_stream();
                            format!("invalid chunked Hub response: {e}")
                        })
                    }
                    Err((_, err)) => {
                        self.reset_broken_stream();
                        Err(err)
                    }
                }
            }
            TransportChunkKind::Event => match self.event_assembler.push(chunk) {
                Ok(ChunkStep::Pending | ChunkStep::IgnoredAborted) => Ok(None),
                Ok(ChunkStep::Complete { payload, .. }) => {
                    let event = serde_json::from_slice::<HubEvent>(&payload).map_err(|e| {
                        self.reset_broken_stream();
                        format!("invalid chunked Hub event: {e}")
                    })?;
                    self.queued_events.push_back(event);
                    Ok(None)
                }
                Err((_, err)) => {
                    self.reset_broken_stream();
                    Err(err)
                }
            },
            TransportChunkKind::Request => {
                self.reset_broken_stream();
                Err("Unexpected Request chunk from Penguins Hub.".into())
            }
        }
    }

    fn send_and_await(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.next_id += 1;
        let id = self.next_id;
        let frames = encode_request_frames(id, &req, &self.transport_limits)?;
        self.response_assembler.clear();
        let is_chunked = frames.len() > 1;
        if is_chunked {
            let _ = self.writer.set_write_timeout(Some(Duration::from_secs(5)));
        }
        for mut encoded in frames {
            encoded.push(b'\n');
            if let Err(err) = self.writer.write_all(&encoded) {
                self.reset_broken_stream();
                return Err(err.to_string());
            }
        }
        if let Err(err) = self.writer.flush() {
            self.reset_broken_stream();
            return Err(err.to_string());
        }
        if is_chunked {
            let _ = self.writer.set_write_timeout(None);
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
                Some(HubWireMessage::Chunk(chunk)) => {
                    if let Some(response) = self.handle_chunk_during_await(id, chunk)? {
                        return Ok(response);
                    }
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
        match &req {
            HubRequest::SubscribeSidebar | HubRequest::SubscribeReview { .. } => {
                self.last_subscription = Some(req.clone());
                self.last_side_subscription = None;
            }
            HubRequest::SubscribeThread {
                pane_id,
                env_id,
                thread_id,
                ..
            } => {
                let parent_changed = match &self.last_subscription {
                    Some(HubRequest::SubscribeThread {
                        pane_id: prev_pane,
                        env_id: prev_env,
                        thread_id: prev_tid,
                        ..
                    }) => prev_pane != pane_id || prev_env != env_id || prev_tid != thread_id,
                    _ => true,
                };
                if parent_changed {
                    self.last_side_subscription = None;
                }
                self.last_subscription = Some(req.clone());
            }
            HubRequest::BindClientWindow { .. } => {
                self.last_window_binding = Some(req.clone());
            }
            _ => {}
        }
        if self.disconnected {
            self.reconnect()?;
        }
        let mut res = self.send_and_await(req.clone());
        if res.is_err() && self.disconnected && !matches!(req, HubRequest::Shutdown) {
            // Reconnect once if the write failed before delivery on a stale socket;
            // do not auto-retry mutations whose reply was lost after write (ADR-0003).
            if matches!(
                req,
                HubRequest::Ping
                    | HubRequest::SubscribeSidebar
                    | HubRequest::SubscribeReview { .. }
                    | HubRequest::SubscribeThread { .. }
                    | HubRequest::SubscribeSideChat { .. }
                    | HubRequest::BindClientWindow { .. }
                    | HubRequest::WindowSidebarState { .. }
                    | HubRequest::GetSidebarSnapshot
                    | HubRequest::ListModels { .. }
                    | HubRequest::ListBranches { .. }
                    | HubRequest::ListProjects { .. }
                    | HubRequest::CheckShellJobs { .. }
                    | HubRequest::PollLocalCliJob { .. }
                    | HubRequest::GetCapabilities { .. }
                    | HubRequest::ResolveThreadCheckout { .. }
                    | HubRequest::CaptureReviewSnapshot { .. }
            ) && self.reconnect().is_ok()
            {
                res = self.send_and_await(req.clone());
            }
        }
        // A rejected replacement leaves the previous side subscription live on the Hub.
        if matches!(res, Ok(HubResponse::Thread(_)))
            && let HubRequest::SubscribeSideChat { thread_id, .. } = &req
        {
            self.last_side_subscription = thread_id.is_some().then_some(req);
        }
        res
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
        if let Some(event) = self.queued_events.pop_front() {
            return Ok(Some(event));
        }
        if self.disconnected {
            self.reconnect()?;
            return Ok(Some(HubEvent::Notice(
                "Reconnected to Penguins Hub.".into(),
            )));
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
                Some(HubWireMessage::Chunk(chunk)) => match chunk.chunk_kind {
                    TransportChunkKind::Event => match self.event_assembler.push(chunk) {
                        Ok(ChunkStep::Pending | ChunkStep::IgnoredAborted) => continue,
                        Ok(ChunkStep::Complete { payload, .. }) => {
                            let event =
                                serde_json::from_slice::<HubEvent>(&payload).map_err(|e| {
                                    self.reset_broken_stream();
                                    format!("invalid chunked Hub event: {e}")
                                })?;
                            return Ok(Some(event));
                        }
                        Err((_, err)) => {
                            self.reset_broken_stream();
                            return Err(err);
                        }
                    },
                    TransportChunkKind::Response => {
                        if timeout.is_zero() {
                            return Ok(None);
                        }
                        continue;
                    }
                    TransportChunkKind::Request => {
                        self.reset_broken_stream();
                        return Err("Unexpected Request chunk from Penguins Hub.".into());
                    }
                },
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
