use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::hub::transport::{
    ChunkAssembler, ChunkStep, TransportLimits, encode_outbound_frames, encode_request_frames,
};
use penguins::hub::{MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES};
use penguins::protocol::{
    HubClient, HubEvent, HubRequest, HubResponse, HubWireMessage, TransportChunk,
    TransportChunkKind,
};
use penguins::review::hash::sha256_hex;
use penguins::review::{
    BaselineSource, CapturedContent, CapturedFileEntry, FileMode, FileVersionDigest,
    ReviewSnapshotRequest, ReviewedBaseline, WorktreeIdentity,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_sock(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "pt-{label}-{}-{nanos:x}-{serial:x}.sock",
        std::process::id()
    ))
}

fn synthetic_large_baseline(payload_bytes: usize) -> ReviewedBaseline {
    let mut overrides = BTreeMap::new();
    let per_file = 256 * 1024;
    let count = payload_bytes.div_ceil(per_file);
    for idx in 0..count {
        let content = format!("line-{idx:03}-{}", "x".repeat(per_file - 16));
        overrides.insert(
            format!("file_{idx:03}.txt"),
            CapturedFileEntry {
                path: format!("file_{idx:03}.txt"),
                exists: true,
                version: Some(FileVersionDigest {
                    mode: FileMode::Regular,
                    byte_len: content.len() as u64,
                    sha256: sha256_hex(content.as_bytes()),
                    git_blob_oid: "0".repeat(40),
                    is_binary: false,
                }),
                content: Some(CapturedContent::Text { text: content }),
                from_untracked: true,
                staged: false,
                unstaged: true,
            },
        );
    }
    ReviewedBaseline {
        schema_version: 1,
        snapshot_id: "snap-synth".into(),
        env_id: "local".into(),
        project_id: "p1".into(),
        thread_id: "t1".into(),
        worktree: WorktreeIdentity {
            checkout_path: PathBuf::from("/tmp/repo"),
            git_dir: PathBuf::from("/tmp/repo/.git"),
            git_common_dir: PathBuf::from("/tmp/repo/.git"),
            is_linked_worktree: false,
            worktree_key: "wt-key".into(),
        },
        head_oid: None,
        head_branch: Some("main".into()),
        captured_at_ms: 1,
        baseline_source: BaselineSource::UncommittedFallback,
        full_review_eligible: true,
        file_overrides: overrides,
        incomplete: false,
    }
}

#[test]
fn frame_limits_remain_unchanged_and_encoded_chunks_stay_within_frame_limits() {
    assert_eq!(MAX_REQUEST_FRAME_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_RESPONSE_FRAME_BYTES, 16 * 1024 * 1024);

    let limits = TransportLimits::default();
    assert_eq!(limits.request_frame_limit, MAX_REQUEST_FRAME_BYTES);
    assert_eq!(limits.response_frame_limit, MAX_RESPONSE_FRAME_BYTES);
    let req = HubRequest::CaptureReviewSnapshot {
        env_id: "local".into(),
        thread_id: "t1".into(),
        request: ReviewSnapshotRequest {
            previous_reviewed: Some(synthetic_large_baseline(5 * 1024 * 1024 + 128 * 1024)),
            ..Default::default()
        },
    };
    let req_frames = encode_request_frames(1, &req, &limits).unwrap();
    assert!(req_frames.len() > 1);
    for frame in &req_frames {
        assert!(frame.len() <= MAX_REQUEST_FRAME_BYTES);
    }

    let big_notice = "n".repeat(17 * 1024 * 1024);
    let msg = HubWireMessage::Response {
        id: 42,
        response: HubResponse::Error(big_notice),
    };
    let mut next_tid = 1;
    let resp_frames = encode_outbound_frames(&msg, &limits, &mut next_tid);
    assert!(resp_frames.len() > 1);
    for frame in &resp_frames {
        assert!(frame.len() <= MAX_RESPONSE_FRAME_BYTES);
    }

    let mut assembler = ChunkAssembler::new_response(&limits);
    let mut reassembled = None;
    for frame in resp_frames {
        let HubWireMessage::Chunk(chunk) = serde_json::from_slice(&frame).unwrap() else {
            panic!("expected chunk frame");
        };
        if let ChunkStep::Complete { id, payload } = assembler.push(chunk).unwrap() {
            assert_eq!(id, 42);
            reassembled = Some(payload);
        }
    }
    let decoded: HubResponse = serde_json::from_slice(&reassembled.unwrap()).unwrap();
    assert!(matches!(decoded, HubResponse::Error(s) if s.len() == 17 * 1024 * 1024));
}

#[test]
fn outbound_overflow_never_drops_responses_or_events() {
    let limits = TransportLimits {
        max_chunked_response_bytes: MAX_RESPONSE_FRAME_BYTES + 256 * 1024,
        ..TransportLimits::default()
    };
    let mut next_tid = 1;
    let resp_msg = HubWireMessage::Response {
        id: 99,
        response: HubResponse::Error("r".repeat(MAX_RESPONSE_FRAME_BYTES + 512 * 1024)),
    };
    let frames = encode_outbound_frames(&resp_msg, &limits, &mut next_tid);
    assert_eq!(frames.len(), 1);
    assert!(frames[0].len() <= limits.response_frame_limit);
    let decoded: HubWireMessage = serde_json::from_slice(&frames[0]).unwrap();
    assert!(matches!(
        decoded,
        HubWireMessage::Response {
            id: 99,
            response: HubResponse::Error(detail)
        } if detail.contains("response transport limit")
    ));

    let event_msg = HubWireMessage::Event {
        event: HubEvent::Notice("e".repeat(MAX_RESPONSE_FRAME_BYTES + 512 * 1024)),
    };
    let frames = encode_outbound_frames(&event_msg, &limits, &mut next_tid);
    assert_eq!(frames.len(), 1);
    let decoded: HubWireMessage = serde_json::from_slice(&frames[0]).unwrap();
    assert!(matches!(
        decoded,
        HubWireMessage::Event {
            event: HubEvent::Error(detail)
        } if detail.contains("response transport limit")
    ));
}

#[test]
fn request_exceeding_max_chunked_bytes_fails_locally_without_breaking_connection() {
    let sock = temp_sock("rl");
    let server = Arc::new(HubServer::new(&sock, Vec::new()).with_state_path(None));
    let worker = thread::spawn({
        let server = server.clone();
        move || server.run().unwrap()
    });
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&sock)
        .unwrap()
        .with_transport_limits(TransportLimits {
            max_chunked_request_bytes: 5 * 1024 * 1024,
            ..TransportLimits::default()
        });
    let oversized_req = HubRequest::CaptureReviewSnapshot {
        env_id: "local".into(),
        thread_id: "t1".into(),
        request: ReviewSnapshotRequest {
            previous_reviewed: Some(synthetic_large_baseline(6 * 1024 * 1024)),
            ..Default::default()
        },
    };
    let err = client.request(oversized_req).unwrap_err();
    assert!(err.contains("transport limit"));
    assert!(matches!(
        client.request(HubRequest::Ping),
        Ok(HubResponse::Pong)
    ));

    assert!(matches!(
        client.request(HubRequest::Shutdown),
        Ok(HubResponse::Ok)
    ));
    worker.join().unwrap();
    let _ = std::fs::remove_file(sock.with_extension("lock"));
}

use std::sync::Arc;

#[test]
fn server_rejects_invalid_or_overflow_request_chunks_explicitly() {
    let sock = temp_sock("sc");
    let server = HubServer::new(&sock, Vec::new())
        .with_state_path(None)
        .with_transport_limits(TransportLimits {
            max_chunked_request_bytes: 512 * 1024,
            max_concurrent_transfers: 2,
            max_chunks_per_transfer: 8,
            ..TransportLimits::default()
        });
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;

    let send_wire = |writer: &mut UnixStream, wire: &HubWireMessage| {
        serde_json::to_writer(&mut *writer, wire).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
    };
    let read_wire = |reader: &mut BufReader<UnixStream>| -> HubWireMessage {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let send_and_read = |writer: &mut UnixStream,
                         reader: &mut BufReader<UnixStream>,
                         wire: HubWireMessage|
     -> HubWireMessage {
        send_wire(writer, &wire);
        read_wire(reader)
    };

    // 1. Over total byte budget (does not allocate 10 MiB)
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Chunk(TransportChunk {
            id: 1,
            chunk_kind: TransportChunkKind::Request,
            chunk_index: 0,
            total_chunks: 2,
            total_bytes: 10 * 1024 * 1024,
            payload_sha256: "a".repeat(64),
            data_b64: BASE64.encode(b"hi"),
        }),
    );
    assert!(
        matches!(resp, HubWireMessage::Response { id: 1, response: HubResponse::Error(msg) } if msg.contains("exceeds maximum size"))
    );

    // 2. Bad SHA-256 on completion
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Chunk(TransportChunk {
            id: 2,
            chunk_kind: TransportChunkKind::Request,
            chunk_index: 0,
            total_chunks: 1,
            total_bytes: 2,
            payload_sha256: "0".repeat(64),
            data_b64: BASE64.encode(b"{}"),
        }),
    );
    assert!(
        matches!(resp, HubWireMessage::Response { id: 2, response: HubResponse::Error(msg) } if msg.contains("SHA-256"))
    );

    // 3. Out-of-order orphaned chunk
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Chunk(TransportChunk {
            id: 3,
            chunk_kind: TransportChunkKind::Request,
            chunk_index: 1,
            total_chunks: 2,
            total_bytes: 4,
            payload_sha256: "b".repeat(64),
            data_b64: BASE64.encode(b"ab"),
        }),
    );
    assert!(
        matches!(resp, HubWireMessage::Response { id: 3, response: HubResponse::Error(msg) } if msg.contains("out-of-order"))
    );

    // 4. Wrong chunk kind
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Chunk(TransportChunk {
            id: 4,
            chunk_kind: TransportChunkKind::Response,
            chunk_index: 0,
            total_chunks: 1,
            total_bytes: 2,
            payload_sha256: "c".repeat(64),
            data_b64: BASE64.encode(b"ab"),
        }),
    );
    assert!(
        matches!(resp, HubWireMessage::Response { id: 4, response: HubResponse::Error(msg) } if msg.contains("Unexpected"))
    );

    // 5. Concurrent transfer bound (max_concurrent_transfers = 2)
    for id in [10u64, 11u64] {
        send_wire(
            &mut writer,
            &HubWireMessage::Chunk(TransportChunk {
                id,
                chunk_kind: TransportChunkKind::Request,
                chunk_index: 0,
                total_chunks: 2,
                total_bytes: 4,
                payload_sha256: "d".repeat(64),
                data_b64: BASE64.encode(b"ab"),
            }),
        );
    }
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Chunk(TransportChunk {
            id: 12,
            chunk_kind: TransportChunkKind::Request,
            chunk_index: 0,
            total_chunks: 2,
            total_bytes: 4,
            payload_sha256: "d".repeat(64),
            data_b64: BASE64.encode(b"ab"),
        }),
    );
    assert!(
        matches!(resp, HubWireMessage::Response { id: 12, response: HubResponse::Error(msg) } if msg.contains("Too many concurrent"))
    );

    // 6. Cleanly shut down after errors
    let resp = send_and_read(
        &mut writer,
        &mut reader,
        HubWireMessage::Request {
            id: 99,
            request: HubRequest::Shutdown,
        },
    );
    assert!(matches!(
        resp,
        HubWireMessage::Response {
            id: 99,
            response: HubResponse::Ok
        }
    ));
    worker.join().unwrap();
    let _ = std::fs::remove_file(sock.with_extension("lock"));
}

#[test]
fn client_rejects_oversized_raw_frame_tampered_chunk_and_truncated_stream() {
    // 1. Oversized unchunked frame > configured response_frame_limit
    {
        const RESPONSE_FRAME_LIMIT: usize = 4 * 1024;
        let sock = temp_sock("orr");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Prevent UnixSocketHubClient::request from reconnecting to the listener
            // backlog after rejecting the frame, which would mask the framing error.
            drop(listener);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let oversized = vec![b'a'; RESPONSE_FRAME_LIMIT + 128];
            let _ = stream.write_all(&oversized);
            let _ = stream.write_all(b"\n");
        });
        let mut client = UnixSocketHubClient::connect(&sock)
            .unwrap()
            .with_transport_limits(TransportLimits {
                response_frame_limit: RESPONSE_FRAME_LIMIT,
                ..TransportLimits::default()
            });
        let err = client.request(HubRequest::Ping).unwrap_err();
        assert!(
            err.contains("exceeds maximum size")
                && err.contains(&format!("({RESPONSE_FRAME_LIMIT} bytes)")),
            "expected oversized frame error for limit {RESPONSE_FRAME_LIMIT}, got: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(sock);
    }

    // 2. Tampered SHA-256 on response chunk
    {
        let sock = temp_sock("tr");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let HubWireMessage::Request { id, .. } = serde_json::from_str(&line).unwrap() else {
                panic!("expected request");
            };
            let payload = serde_json::to_vec(&HubResponse::Pong).unwrap();
            let wire = HubWireMessage::Chunk(TransportChunk {
                id,
                chunk_kind: TransportChunkKind::Response,
                chunk_index: 0,
                total_chunks: 1,
                total_bytes: payload.len(),
                payload_sha256: "f".repeat(64),
                data_b64: BASE64.encode(&payload),
            });
            serde_json::to_writer(&mut stream, &wire).unwrap();
            stream.write_all(b"\n").unwrap();
        });
        let mut client = UnixSocketHubClient::connect(&sock).unwrap();
        let err = client.request(HubRequest::Ping).unwrap_err();
        assert!(
            err.contains("SHA-256"),
            "expected SHA-256 mismatch error, got: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(sock);
    }

    // 3. Truncated mid-chunk disconnect
    {
        let sock = temp_sock("tc");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let HubWireMessage::Request { id, .. } = serde_json::from_str(&line).unwrap() else {
                panic!("expected request");
            };
            let payload = serde_json::to_vec(&HubResponse::Pong).unwrap();
            let wire = HubWireMessage::Chunk(TransportChunk {
                id,
                chunk_kind: TransportChunkKind::Response,
                chunk_index: 0,
                total_chunks: 2,
                total_bytes: payload.len() * 2,
                payload_sha256: sha256_hex(&payload),
                data_b64: BASE64.encode(&payload),
            });
            serde_json::to_writer(&mut stream, &wire).unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
        });
        let mut client = UnixSocketHubClient::connect(&sock).unwrap();
        let err = client.request(HubRequest::Ping).unwrap_err();
        assert!(
            err.contains("closed the connection"),
            "expected closed connection error, got: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(sock);
    }
}

#[test]
fn chunked_events_reassemble_when_interleaved_and_across_nonblocking_polls() {
    let sock = temp_sock("ce");
    let listener = UnixListener::bind(&sock).unwrap();
    let (tx_ready, rx_ready) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let HubWireMessage::Request { id, .. } = serde_json::from_str(&line).unwrap() else {
            panic!("expected request");
        };

        // Send a 2-chunk HubEvent interleaved with a 2-chunk HubResponse.
        let ev_payload = serde_json::to_vec(&HubEvent::Notice("interleaved-event".into())).unwrap();
        let ev_sha = sha256_hex(&ev_payload);
        let ev_mid = ev_payload.len() / 2;

        let resp_payload = serde_json::to_vec(&HubResponse::Pong).unwrap();
        let resp_sha = sha256_hex(&resp_payload);
        let resp_mid = resp_payload.len() / 2;

        let frames = [
            HubWireMessage::Chunk(TransportChunk {
                id: 77,
                chunk_kind: TransportChunkKind::Event,
                chunk_index: 0,
                total_chunks: 2,
                total_bytes: ev_payload.len(),
                payload_sha256: ev_sha.clone(),
                data_b64: BASE64.encode(&ev_payload[..ev_mid]),
            }),
            HubWireMessage::Chunk(TransportChunk {
                id,
                chunk_kind: TransportChunkKind::Response,
                chunk_index: 0,
                total_chunks: 2,
                total_bytes: resp_payload.len(),
                payload_sha256: resp_sha.clone(),
                data_b64: BASE64.encode(&resp_payload[..resp_mid]),
            }),
            HubWireMessage::Chunk(TransportChunk {
                id: 77,
                chunk_kind: TransportChunkKind::Event,
                chunk_index: 1,
                total_chunks: 2,
                total_bytes: ev_payload.len(),
                payload_sha256: ev_sha,
                data_b64: BASE64.encode(&ev_payload[ev_mid..]),
            }),
            HubWireMessage::Chunk(TransportChunk {
                id,
                chunk_kind: TransportChunkKind::Response,
                chunk_index: 1,
                total_chunks: 2,
                total_bytes: resp_payload.len(),
                payload_sha256: resp_sha,
                data_b64: BASE64.encode(&resp_payload[resp_mid..]),
            }),
        ];
        for frame in frames {
            serde_json::to_writer(&mut stream, &frame).unwrap();
            stream.write_all(b"\n").unwrap();
        }
        stream.flush().unwrap();

        // Now send chunk 0 of a second chunked event, wait for client zero-timeout poll, then send chunk 1.
        let ev2_payload = serde_json::to_vec(&HubEvent::Notice("polled-event".into())).unwrap();
        let ev2_sha = sha256_hex(&ev2_payload);
        let ev2_mid = ev2_payload.len() / 2;
        serde_json::to_writer(
            &mut stream,
            &HubWireMessage::Chunk(TransportChunk {
                id: 78,
                chunk_kind: TransportChunkKind::Event,
                chunk_index: 0,
                total_chunks: 2,
                total_bytes: ev2_payload.len(),
                payload_sha256: ev2_sha.clone(),
                data_b64: BASE64.encode(&ev2_payload[..ev2_mid]),
            }),
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
        rx_ready.recv().unwrap();

        serde_json::to_writer(
            &mut stream,
            &HubWireMessage::Chunk(TransportChunk {
                id: 78,
                chunk_kind: TransportChunkKind::Event,
                chunk_index: 1,
                total_chunks: 2,
                total_bytes: ev2_payload.len(),
                payload_sha256: ev2_sha,
                data_b64: BASE64.encode(&ev2_payload[ev2_mid..]),
            }),
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
    });

    let mut client = UnixSocketHubClient::connect(&sock).unwrap();
    assert!(matches!(
        client.request(HubRequest::Ping).unwrap(),
        HubResponse::Pong
    ));
    assert!(matches!(
        client.poll_event(Duration::ZERO).unwrap(),
        Some(HubEvent::Notice(ref msg)) if msg == "interleaved-event"
    ));

    // Only chunk 0 of event 78 has arrived so far: nonblocking poll returns Ok(None) cleanly.
    assert_eq!(client.poll_event(Duration::ZERO).unwrap(), None);
    tx_ready.send(()).unwrap();
    assert!(matches!(
        client.poll_event(Duration::from_secs(2)).unwrap(),
        Some(HubEvent::Notice(ref msg)) if msg == "polled-event"
    ));

    server.join().unwrap();
    let _ = std::fs::remove_file(sock);
}
