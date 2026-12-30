//! Bounded chunked wire transport for large Hub requests, responses, and events.
//!
//! Keeps individual Unix-socket lines strictly within `MAX_REQUEST_FRAME_BYTES` (4 MiB) and
//! `MAX_RESPONSE_FRAME_BYTES` (16 MiB) while transparently transferring larger payloads such as
//! default 8 MiB `ReviewSnapshot` responses and >5 MiB `ReviewedBaseline` requests.
//!
//! # Guarantees
//! - **No silent drops:** Outbound messages that exceed `max_chunked_response_bytes` or fail
//!   serialization are converted into explicit `HubResponse::Error` / `HubEvent::Error` frames.
//! - **Bounded resources:** Enforces strict per-frame, per-transfer, chunk-count, and
//!   concurrent-transfer bounds before allocating full assembly buffers.
//! - **Integrity validation:** Verifies contiguous chunk indices, consistent metadata, byte
//!   length, and SHA-256 payload digest before deserializing reassembled payloads.

use crate::hub::{MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES};
use crate::protocol::{
    HubEvent, HubRequest, HubResponse, HubWireMessage, TransportChunk, TransportChunkKind,
};
use crate::review::hash::sha256_hex;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};

pub const DEFAULT_REQUEST_CHUNK_RAW_BYTES: usize = 1024 * 1024;
pub const DEFAULT_RESPONSE_CHUNK_RAW_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_CHUNKED_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MAX_CHUNKED_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_TRANSFERS: usize = 4;
pub const DEFAULT_MAX_CHUNKS_PER_TRANSFER: usize = 256;
const MAX_ABORTED_TRACKED: usize = 16;

/// Explicit frame and chunked-transfer resource bounds enforced by client and server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportLimits {
    pub request_frame_limit: usize,
    pub response_frame_limit: usize,
    pub request_chunk_raw_bytes: usize,
    pub response_chunk_raw_bytes: usize,
    pub max_chunked_request_bytes: usize,
    pub max_chunked_response_bytes: usize,
    pub max_concurrent_transfers: usize,
    pub max_chunks_per_transfer: usize,
}

impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            request_frame_limit: MAX_REQUEST_FRAME_BYTES,
            response_frame_limit: MAX_RESPONSE_FRAME_BYTES,
            request_chunk_raw_bytes: DEFAULT_REQUEST_CHUNK_RAW_BYTES,
            response_chunk_raw_bytes: DEFAULT_RESPONSE_CHUNK_RAW_BYTES,
            max_chunked_request_bytes: DEFAULT_MAX_CHUNKED_REQUEST_BYTES,
            max_chunked_response_bytes: DEFAULT_MAX_CHUNKED_RESPONSE_BYTES,
            max_concurrent_transfers: DEFAULT_MAX_CONCURRENT_TRANSFERS,
            max_chunks_per_transfer: DEFAULT_MAX_CHUNKS_PER_TRANSFER,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BorrowedWireRequest<'a> {
    Request { id: u64, request: &'a HubRequest },
}

/// Encodes a client `HubRequest` into one or more wire frames, each strictly `<= request_frame_limit`.
pub fn encode_request_frames(
    id: u64,
    request: &HubRequest,
    limits: &TransportLimits,
) -> Result<Vec<Vec<u8>>, String> {
    let single = serde_json::to_vec(&BorrowedWireRequest::Request { id, request })
        .map_err(|e| format!("Failed to serialize Hub request: {e}"))?;
    if single.len() <= limits.request_frame_limit {
        return Ok(vec![single]);
    }
    let payload = serde_json::to_vec(request)
        .map_err(|e| format!("Failed to serialize Hub request payload: {e}"))?;
    if payload.len() > limits.max_chunked_request_bytes {
        return Err(format!(
            "Hub request exceeds the {}-byte transport limit ({} bytes).",
            limits.max_chunked_request_bytes,
            payload.len()
        ));
    }
    encode_chunk_frames(
        id,
        TransportChunkKind::Request,
        &payload,
        limits.request_chunk_raw_bytes,
        limits.request_frame_limit,
        limits.max_chunks_per_transfer,
    )
}

/// Encodes an outbound `HubWireMessage` (`Response` or `Event`) into bounded wire frames.
///
/// Never silently drops a message: overflow or serialization failures produce an explicit
/// `HubResponse::Error` or `HubEvent::Error` frame within `limits.response_frame_limit`.
pub fn encode_outbound_frames(
    message: &HubWireMessage,
    limits: &TransportLimits,
    next_event_transfer_id: &mut u64,
) -> Vec<Vec<u8>> {
    match serde_json::to_vec(message) {
        Ok(single) if single.len() <= limits.response_frame_limit => return vec![single],
        Err(err) => {
            return vec![encode_fallback_error(
                message,
                &format!("Failed to serialize Hub response: {err}"),
                limits.response_frame_limit,
            )];
        }
        Ok(_) => {}
    }

    let (id, kind, payload_res) = match message {
        HubWireMessage::Response { id, response } => (
            *id,
            TransportChunkKind::Response,
            serde_json::to_vec(response),
        ),
        HubWireMessage::Event { event } => {
            let tid = *next_event_transfer_id;
            *next_event_transfer_id = next_event_transfer_id.wrapping_add(1);
            (tid, TransportChunkKind::Event, serde_json::to_vec(event))
        }
        HubWireMessage::Request { .. } | HubWireMessage::Chunk(_) => {
            return vec![encode_fallback_error(
                message,
                "Unsupported outbound Hub wire message.",
                limits.response_frame_limit,
            )];
        }
    };

    let payload = match payload_res {
        Ok(bytes) => bytes,
        Err(err) => {
            return vec![encode_fallback_error(
                message,
                &format!("Failed to serialize Hub payload: {err}"),
                limits.response_frame_limit,
            )];
        }
    };

    if payload.len() > limits.max_chunked_response_bytes {
        let detail = format!(
            "Hub update exceeded the {}-byte response transport limit ({} bytes).",
            limits.max_chunked_response_bytes,
            payload.len()
        );
        return vec![encode_fallback_error(
            message,
            &detail,
            limits.response_frame_limit,
        )];
    }

    match encode_chunk_frames(
        id,
        kind,
        &payload,
        limits.response_chunk_raw_bytes,
        limits.response_frame_limit,
        limits.max_chunks_per_transfer,
    ) {
        Ok(frames) => frames,
        Err(err) => vec![encode_fallback_error(
            message,
            &err,
            limits.response_frame_limit,
        )],
    }
}

/// Encodes a single message within `limit`, falling back to a bounded error frame when oversized.
pub fn encode_single_frame_with_fallback(
    message: &HubWireMessage,
    limit: usize,
) -> serde_json::Result<Vec<u8>> {
    let encoded = serde_json::to_vec(message)?;
    if encoded.len() <= limit {
        return Ok(encoded);
    }
    let detail = format!("Hub update exceeded the {limit}-byte response limit.");
    Ok(encode_fallback_error(message, &detail, limit))
}

fn encode_chunk_frames(
    id: u64,
    chunk_kind: TransportChunkKind,
    payload: &[u8],
    raw_chunk_bytes: usize,
    frame_limit: usize,
    max_chunks: usize,
) -> Result<Vec<Vec<u8>>, String> {
    if raw_chunk_bytes == 0 || max_chunks == 0 {
        return Err("Invalid Hub transport chunk configuration.".into());
    }
    if payload.is_empty() {
        return Err("Cannot chunk an empty Hub payload.".into());
    }
    let total_chunks = payload.len().div_ceil(raw_chunk_bytes);
    if total_chunks > max_chunks {
        return Err(format!(
            "Hub payload requires {total_chunks} chunks, exceeding limit of {max_chunks}."
        ));
    }
    let payload_sha256 = sha256_hex(payload);
    let mut frames = Vec::with_capacity(total_chunks);
    for (chunk_index, slice) in payload.chunks(raw_chunk_bytes).enumerate() {
        let chunk = HubWireMessage::Chunk(TransportChunk {
            id,
            chunk_kind,
            chunk_index,
            total_chunks,
            total_bytes: payload.len(),
            payload_sha256: payload_sha256.clone(),
            data_b64: BASE64.encode(slice),
        });
        let encoded =
            serde_json::to_vec(&chunk).map_err(|e| format!("Encode Hub transport chunk: {e}"))?;
        if encoded.len() > frame_limit {
            return Err(format!(
                "Encoded Hub chunk ({} bytes) exceeds frame limit ({frame_limit} bytes).",
                encoded.len()
            ));
        }
        frames.push(encoded);
    }
    Ok(frames)
}

fn encode_fallback_error(message: &HubWireMessage, detail: &str, frame_limit: usize) -> Vec<u8> {
    let build = |msg: &str| match message {
        HubWireMessage::Response { id, .. } => HubWireMessage::Response {
            id: *id,
            response: HubResponse::Error(msg.to_owned()),
        },
        _ => HubWireMessage::Event {
            event: HubEvent::Error(msg.to_owned()),
        },
    };
    if let Ok(encoded) = serde_json::to_vec(&build(detail))
        && encoded.len() <= frame_limit
    {
        return encoded;
    }
    // Truncate detail on UTF-8 boundaries so the error frame itself fits within `frame_limit`.
    let mut end = detail.len().min(frame_limit);
    while end > 0 {
        while end > 0 && !detail.is_char_boundary(end) {
            end -= 1;
        }
        if let Ok(encoded) = serde_json::to_vec(&build(&detail[..end]))
            && encoded.len() <= frame_limit
        {
            return encoded;
        }
        end = end.saturating_sub(16);
    }
    serde_json::to_vec(&build("Hub response limit exceeded.")).unwrap_or_default()
}

/// Result of feeding one [`TransportChunk`] into [`ChunkAssembler::push`].
#[derive(Debug, PartialEq, Eq)]
pub enum ChunkStep {
    Pending,
    IgnoredAborted,
    Complete { id: u64, payload: Vec<u8> },
}

#[derive(Debug)]
struct InFlightTransfer {
    expected_index: usize,
    total_chunks: usize,
    total_bytes: usize,
    payload_sha256: String,
    buffer: Vec<u8>,
}

/// Bounded stateful reassembler for chunked Hub wire transfers.
pub struct ChunkAssembler {
    allowed_kind: TransportChunkKind,
    max_total_bytes: usize,
    max_concurrent: usize,
    max_chunks: usize,
    in_flight: HashMap<u64, InFlightTransfer>,
    aborted_ids: VecDeque<u64>,
}

impl ChunkAssembler {
    pub fn new_request(limits: &TransportLimits) -> Self {
        Self {
            allowed_kind: TransportChunkKind::Request,
            max_total_bytes: limits.max_chunked_request_bytes,
            max_concurrent: limits.max_concurrent_transfers,
            max_chunks: limits.max_chunks_per_transfer,
            in_flight: HashMap::new(),
            aborted_ids: VecDeque::new(),
        }
    }

    pub fn new_response(limits: &TransportLimits) -> Self {
        Self {
            allowed_kind: TransportChunkKind::Response,
            max_total_bytes: limits.max_chunked_response_bytes,
            max_concurrent: limits.max_concurrent_transfers,
            max_chunks: limits.max_chunks_per_transfer,
            in_flight: HashMap::new(),
            aborted_ids: VecDeque::new(),
        }
    }

    pub fn new_event(limits: &TransportLimits) -> Self {
        Self {
            allowed_kind: TransportChunkKind::Event,
            max_total_bytes: limits.max_chunked_response_bytes,
            max_concurrent: limits.max_concurrent_transfers,
            max_chunks: limits.max_chunks_per_transfer,
            in_flight: HashMap::new(),
            aborted_ids: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.in_flight.clear();
        self.aborted_ids.clear();
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    fn record_aborted(&mut self, id: u64) {
        self.in_flight.remove(&id);
        if !self.aborted_ids.contains(&id) {
            if self.aborted_ids.len() >= MAX_ABORTED_TRACKED {
                self.aborted_ids.pop_front();
            }
            self.aborted_ids.push_back(id);
        }
    }

    pub fn push(&mut self, chunk: TransportChunk) -> Result<ChunkStep, (u64, String)> {
        let id = chunk.id;
        if chunk.chunk_kind != self.allowed_kind {
            return Err((
                id,
                format!(
                    "Unexpected {:?} chunk (expected {:?}).",
                    chunk.chunk_kind, self.allowed_kind
                ),
            ));
        }

        if chunk.chunk_index == 0 {
            self.aborted_ids.retain(|&aborted| aborted != id);
        } else if self.aborted_ids.contains(&id) {
            return Ok(ChunkStep::IgnoredAborted);
        }

        if chunk.total_chunks == 0 || chunk.total_chunks > self.max_chunks {
            self.record_aborted(id);
            return Err((
                id,
                format!(
                    "Invalid chunk count {} (allowed 1..={}).",
                    chunk.total_chunks, self.max_chunks
                ),
            ));
        }
        if chunk.total_bytes == 0 || chunk.total_bytes > self.max_total_bytes {
            self.record_aborted(id);
            return Err((
                id,
                format!(
                    "Chunked transfer exceeds maximum size ({} bytes > {} bytes).",
                    chunk.total_bytes, self.max_total_bytes
                ),
            ));
        }
        if chunk.chunk_index >= chunk.total_chunks {
            self.record_aborted(id);
            return Err((
                id,
                format!(
                    "Chunk index {} out of range for {} chunks.",
                    chunk.chunk_index, chunk.total_chunks
                ),
            ));
        }
        if !is_valid_sha256_hex(&chunk.payload_sha256) {
            self.record_aborted(id);
            return Err((id, "Invalid SHA-256 digest in Hub transport chunk.".into()));
        }

        let decoded = match BASE64.decode(&chunk.data_b64) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                self.record_aborted(id);
                return Err((id, "Empty payload in Hub transport chunk.".into()));
            }
            Err(err) => {
                self.record_aborted(id);
                return Err((id, format!("Invalid base64 in Hub transport chunk: {err}")));
            }
        };

        if chunk.chunk_index == 0 {
            if self.in_flight.contains_key(&id) {
                self.record_aborted(id);
                return Err((id, "Duplicate start chunk for Hub transfer.".into()));
            }
            if self.in_flight.len() >= self.max_concurrent {
                self.record_aborted(id);
                return Err((
                    id,
                    format!(
                        "Too many concurrent chunked Hub transfers (limit {}).",
                        self.max_concurrent
                    ),
                ));
            }
            if decoded.len() > chunk.total_bytes {
                self.record_aborted(id);
                return Err((
                    id,
                    "Chunk payload exceeds declared total byte length.".into(),
                ));
            }
            self.in_flight.insert(
                id,
                InFlightTransfer {
                    expected_index: 1,
                    total_chunks: chunk.total_chunks,
                    total_bytes: chunk.total_bytes,
                    payload_sha256: chunk.payload_sha256,
                    buffer: decoded,
                },
            );
        } else {
            let Some(entry) = self.in_flight.get_mut(&id) else {
                self.record_aborted(id);
                return Err((
                    id,
                    "Received out-of-order or orphaned transport chunk.".into(),
                ));
            };
            if entry.expected_index != chunk.chunk_index
                || entry.total_chunks != chunk.total_chunks
                || entry.total_bytes != chunk.total_bytes
                || entry.payload_sha256 != chunk.payload_sha256
            {
                self.record_aborted(id);
                return Err((id, "Inconsistent metadata in Hub transport chunk.".into()));
            }
            let Some(new_len) = entry.buffer.len().checked_add(decoded.len()) else {
                self.record_aborted(id);
                return Err((id, "Chunked transfer byte length overflow.".into()));
            };
            if new_len > entry.total_bytes {
                self.record_aborted(id);
                return Err((
                    id,
                    "Chunk payload exceeds declared total byte length.".into(),
                ));
            }
            entry.buffer.extend_from_slice(&decoded);
            entry.expected_index += 1;
        }

        let is_complete = self
            .in_flight
            .get(&id)
            .is_some_and(|e| e.expected_index == e.total_chunks);
        if !is_complete {
            return Ok(ChunkStep::Pending);
        }

        let entry = self
            .in_flight
            .remove(&id)
            .expect("checked in_flight entry exists");
        if entry.buffer.len() != entry.total_bytes {
            return Err((
                id,
                format!(
                    "Chunked transfer length mismatch (expected {} bytes, got {}).",
                    entry.total_bytes,
                    entry.buffer.len()
                ),
            ));
        }
        let actual_sha = sha256_hex(&entry.buffer);
        if actual_sha != entry.payload_sha256 {
            return Err((
                id,
                "Chunked transfer SHA-256 integrity verification failed.".into(),
            ));
        }
        Ok(ChunkStep::Complete {
            id,
            payload: entry.buffer,
        })
    }
}

fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
