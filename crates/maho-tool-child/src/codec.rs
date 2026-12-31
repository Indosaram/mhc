//! Length-prefixed binary frames for the tool-child channel (`codec.ts`). A frame is a 4-byte big-endian body length
//! followed by that many bytes of UTF-8 JSON. No delimiter, no NDJSON.

use std::fmt;

use serde_json::Value;

use crate::protocol::{TOOL_CHILD_LIMITS, ToolChildMessage};
use crate::protocol_guard::{is_tool_child_message, is_valid_tool_child_message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChildCodecErrorCode {
    ToolChildFrameTooLarge,
    ToolChildTruncated,
    ToolChildMalformed,
    ToolChildEncodeInvalid,
}

impl ToolChildCodecErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolChildFrameTooLarge => "tool_child_frame_too_large",
            Self::ToolChildTruncated => "tool_child_truncated",
            Self::ToolChildMalformed => "tool_child_malformed",
            Self::ToolChildEncodeInvalid => "tool_child_encode_invalid",
        }
    }
}

/// `ToolChildCodecError`: `message` is `"<code>: <detail>"`, like upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChildCodecError {
    pub code: ToolChildCodecErrorCode,
    pub message: String,
}

impl ToolChildCodecError {
    pub fn new(code: ToolChildCodecErrorCode, message: &str) -> Self {
        Self {
            code,
            message: format!("{}: {message}", code.as_str()),
        }
    }
}

impl fmt::Display for ToolChildCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolChildCodecError {}

/// A frame is a 4-byte big-endian body length followed by that many bytes of UTF-8 JSON. No delimiter, no NDJSON.
pub const FRAME_HEADER_BYTES: usize = 4;

fn too_large(bytes: usize) -> ToolChildCodecError {
    ToolChildCodecError::new(
        ToolChildCodecErrorCode::ToolChildFrameTooLarge,
        &format!("{bytes} bytes exceeds {}", TOOL_CHILD_LIMITS.frame_bytes),
    )
}

pub fn encode_frame(message: &ToolChildMessage) -> Result<Vec<u8>, ToolChildCodecError> {
    // PERF-DIVERGENCE(senpi tool-child codec.ts): upstream serializes to JSON, reparses the entire
    // body back into a dynamic Value for `is_tool_child_message`, and allocates a second buffer to
    // prepend the 4-byte length header. We serialize once directly after a 4-byte header slot,
    // validate the typed invariants directly on `&ToolChildMessage`, and patch the length header in
    // place. Wire bytes and error codes/precedence are identical.
    let invalid = || {
        ToolChildCodecError::new(
            ToolChildCodecErrorCode::ToolChildEncodeInvalid,
            "the message serializes to a frame the peer's guard rejects",
        )
    };
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0u8; FRAME_HEADER_BYTES]);
    serde_json::to_writer(&mut frame, message).map_err(|_| invalid())?;
    let body_bytes = frame.len() - FRAME_HEADER_BYTES;
    if body_bytes > TOOL_CHILD_LIMITS.frame_bytes {
        return Err(too_large(body_bytes));
    }
    if !is_valid_tool_child_message(message) {
        return Err(invalid());
    }
    frame[..FRAME_HEADER_BYTES].copy_from_slice(&(body_bytes as u32).to_be_bytes());
    Ok(frame)
}

fn parse_body(body: &[u8]) -> Result<ToolChildMessage, ToolChildCodecError> {
    let malformed = |detail: &str| {
        ToolChildCodecError::new(ToolChildCodecErrorCode::ToolChildMalformed, detail)
    };
    let value: Value =
        serde_json::from_slice(body).map_err(|_| malformed("frame body is not JSON"))?;
    if !is_tool_child_message(&value) {
        return Err(malformed("frame is not a protocol message"));
    }
    ToolChildMessage::from_value(value).map_err(|_| malformed("frame is not a protocol message"))
}

/// Incremental decoder for one channel direction. A length header above the cap is refused as soon as its four bytes
/// arrive, before any body buffer exists. Any codec error is terminal: the stream is never resynchronized, so nothing
/// after a bad frame can be silently skipped.
#[derive(Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
    body_bytes: Option<usize>,
    failure: Option<ToolChildCodecError>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffer.len()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<ToolChildMessage>, ToolChildCodecError> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        self.buffer.extend_from_slice(chunk);
        let mut messages = Vec::new();
        match self.drain(&mut messages) {
            Ok(()) => Ok(messages),
            Err(error) => {
                self.fail(error.clone());
                Err(error)
            }
        }
    }

    fn drain(&mut self, messages: &mut Vec<ToolChildMessage>) -> Result<(), ToolChildCodecError> {
        // PERF-DIVERGENCE(senpi tool-child codec.ts): upstream slices/drains the front of the
        // receive buffer on every frame (and this port previously drained header and body via
        // `Vec::drain(..)` + `.collect::<Vec<u8>>()` per frame, causing O(N^2) memmoves on bursts).
        // We advance a `read_pos` cursor across `self.buffer`, pass borrowed body slices directly
        // to `parse_body`, and compact `self.buffer` at most once after the loop. Decoded messages,
        // `buffered_bytes()`, and sticky failure semantics are identical.
        let mut read_pos = 0usize;
        let mut result = Ok(());
        loop {
            let body_bytes = match self.body_bytes {
                Some(bytes) => bytes,
                None => {
                    let Some(header) = self.buffer[read_pos..].first_chunk::<FRAME_HEADER_BYTES>()
                    else {
                        break;
                    };
                    let length = u32::from_be_bytes(*header) as usize;
                    if length > TOOL_CHILD_LIMITS.frame_bytes {
                        result = Err(too_large(length));
                        break;
                    }
                    read_pos += FRAME_HEADER_BYTES;
                    self.body_bytes = Some(length);
                    length
                }
            };
            if self.buffer.len() - read_pos < body_bytes {
                break;
            }
            let body_end = read_pos + body_bytes;
            let parsed = parse_body(&self.buffer[read_pos..body_end]);
            read_pos = body_end;
            self.body_bytes = None;
            match parsed {
                Ok(message) => messages.push(message),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        if read_pos == self.buffer.len() {
            self.buffer.clear();
        } else if read_pos > 0 {
            self.buffer.drain(..read_pos);
        }
        result
    }

    pub fn end(&mut self) -> Result<(), ToolChildCodecError> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        if self.buffer.is_empty() && self.body_bytes.is_none() {
            return Ok(());
        }
        let truncated = ToolChildCodecError::new(
            ToolChildCodecErrorCode::ToolChildTruncated,
            &format!(
                "stream ended inside a frame ({} of {} bytes)",
                self.buffer.len(),
                self.body_bytes.unwrap_or(FRAME_HEADER_BYTES)
            ),
        );
        self.fail(truncated.clone());
        Err(truncated)
    }

    fn fail(&mut self, error: ToolChildCodecError) {
        self.failure = Some(error);
        self.buffer = Vec::new();
        self.body_bytes = None;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::protocol::{
        ChildToServer, HostCallKind, LaunchApi, LaunchContainment, LaunchLifetime, LaunchOrigin,
        PayloadRef, RefControl, RefNackReason, ServerToChild,
    };
    use crate::protocol_guard::tool_child_message_types;

    fn a_ref() -> PayloadRef {
        PayloadRef {
            ref_id: "r-1".into(),
            generation: 3,
            bytes: 10,
            sha256: "a".repeat(64),
        }
    }

    fn samples() -> Vec<ToolChildMessage> {
        use ChildToServer as C;
        use ServerToChild as S;
        let launch = |containment, id: &str| -> ToolChildMessage {
            C::Launch {
                launch_id: id.into(),
                job_id: "j1".into(),
                origin: LaunchOrigin::Tool,
                api: LaunchApi::BunSpawn,
                containment,
                lifetime: LaunchLifetime::Owned,
                pid: Some(10),
                pgid: Some(10),
            }
            .into()
        };
        vec![
            launch(LaunchContainment::OwnGroup, "l-own-group"),
            launch(LaunchContainment::Inherited, "l-inherited"),
            launch(LaunchContainment::Job, "l-job"),
            launch(LaunchContainment::Breakaway, "l-breakaway"),
            C::Launch {
                launch_id: "l-det".into(),
                job_id: "j1".into(),
                origin: LaunchOrigin::Kernel,
                api: LaunchApi::CpSpawn,
                containment: LaunchContainment::Breakaway,
                lifetime: LaunchLifetime::Detached,
                pid: None,
                pgid: None,
            }
            .into(),
            S::LaunchAck {
                launch_id: "l-1".into(),
            }
            .into(),
            C::LaunchProof {
                launch_id: "l-1".into(),
                ack_tick: Some(4),
                invoke_tick: 5,
            }
            .into(),
            C::LaunchProof {
                launch_id: "l-2".into(),
                ack_tick: None,
                invoke_tick: 6,
            }
            .into(),
            S::Ping { seq: 1 }.into(),
            C::Pong { seq: 1 }.into(),
            C::CancelAck {
                job_id: "j1".into(),
            }
            .into(),
            C::LaunchDone {
                launch_id: "l-1".into(),
                exit_code: Some(0),
                signal: None,
            }
            .into(),
            C::LaunchDone {
                launch_id: "l-2".into(),
                exit_code: None,
                signal: Some("SIGTERM".into()),
            }
            .into(),
            C::CommandStarted {
                launch_id: "l-1".into(),
                pid: 77,
                started_at_ms: 1234,
                creator_in_job: true,
                breakaway: false,
            }
            .into(),
            S::SlotQuery {
                launch_id: "l-1".into(),
            }
            .into(),
            C::SlotState {
                launch_id: "l-1".into(),
                ack_tick: None,
                invoke_tick: None,
                invocations: 0,
            }
            .into(),
            C::SlotState {
                launch_id: "l-1".into(),
                ack_tick: Some(4),
                invoke_tick: Some(5),
                invocations: 1,
            }
            .into(),
            C::Trace {
                at_ms: 1,
                event: "job_start".into(),
                detail: json!({"kind": "grep", "ok": true, "n": 3})
                    .as_object()
                    .cloned(),
            }
            .into(),
            C::Trace {
                at_ms: 2,
                event: "idle".into(),
                detail: None,
            }
            .into(),
            C::Batch {
                job_id: "j-parse".into(),
                done: false,
                entries: vec![
                    crate::protocol::ParsedEntryMeta {
                        id: "e1".into(),
                        parent_id: None,
                        line_offset: 0,
                        line_bytes: 120,
                        line_delta: 0,
                        entry: Some(json!({"type": "message"})),
                    },
                    crate::protocol::ParsedEntryMeta {
                        id: "e2".into(),
                        parent_id: Some("e1".into()),
                        line_offset: 121,
                        line_bytes: 4096,
                        line_delta: -3500,
                        entry: None,
                    },
                ],
            }
            .into(),
            C::Hello {
                generation: 3,
                pid: 99,
                protocol: 2,
                job_kinds: vec!["module".into()],
            }
            .into(),
            C::Update {
                job_id: "j1".into(),
                seq: 1,
                value: Some(json!({"index": 1})),
                value_ref: None,
            }
            .into(),
            S::UpdateAck {
                job_id: "j1".into(),
                seq: 1,
            }
            .into(),
            S::HelloAck { generation: 3 }.into(),
            C::Heartbeat { seq: 7 }.into(),
            S::Job {
                job_id: "j1".into(),
                kind: "read".into(),
                parent_job_id: None,
                args: Some(json!({"path": "a\nb.txt"})),
                args_ref: None,
            }
            .into(),
            S::Job {
                job_id: "j2".into(),
                kind: "write".into(),
                parent_job_id: Some("j1".into()),
                args: None,
                args_ref: Some(a_ref()),
            }
            .into(),
            S::Cancel {
                job_id: "j1".into(),
            }
            .into(),
            C::Result {
                job_id: "j1".into(),
                value: json!({"content": [{"type": "text", "text": "line\n"}]}),
            }
            .into(),
            C::Result {
                job_id: "j3".into(),
                value: Value::Null,
            }
            .into(),
            C::ResultRef {
                job_id: "j1".into(),
                r#ref: a_ref(),
            }
            .into(),
            C::JobError {
                job_id: "j1".into(),
                code: "tool_failed".into(),
                message: "boom".into(),
            }
            .into(),
            C::JobRefused {
                job_id: "j9".into(),
                code: "tool_child_jobs_full".into(),
            }
            .into(),
            C::HostCall {
                call_id: "c1".into(),
                job_id: "j1".into(),
                kind: HostCallKind::Tool,
                name: Some("read".into()),
                args: Some(json!({"path": "x"})),
                args_ref: None,
            }
            .into(),
            C::HostCall {
                call_id: "c2".into(),
                job_id: "j1".into(),
                kind: HostCallKind::Tool,
                name: Some("write".into()),
                args: None,
                args_ref: Some(a_ref()),
            }
            .into(),
            C::HostCall {
                call_id: "c3".into(),
                job_id: "j1".into(),
                kind: HostCallKind::ListTools,
                name: None,
                args: None,
                args_ref: None,
            }
            .into(),
            S::HostReply {
                call_id: "c1".into(),
                value: Some(json!([1, 2])),
                value_ref: None,
                error: None,
            }
            .into(),
            S::HostReply {
                call_id: "c2".into(),
                value: None,
                value_ref: Some(a_ref()),
                error: None,
            }
            .into(),
            S::HostReply {
                call_id: "c3".into(),
                value: None,
                value_ref: None,
                error: Some("denied".into()),
            }
            .into(),
            S::HostCallRefused {
                call_id: "c265".into(),
                code: "host_call_capacity".into(),
            }
            .into(),
            C::Wake {
                wake_id: "w1".into(),
                source: "monitor".into(),
                bytes: 12,
                value: None,
            }
            .into(),
            S::WakeAck {
                wake_id: "w1".into(),
            }
            .into(),
            RefControl::RefAck {
                ref_id: "r-1".into(),
            }
            .into(),
            RefControl::RefNack {
                ref_id: "r-1".into(),
                reason: RefNackReason::Cancelled,
            }
            .into(),
            S::Shutdown.into(),
        ]
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn codec_error<T>(run: Result<T, ToolChildCodecError>) -> Option<ToolChildCodecErrorCode> {
        run.err().map(|error| error.code)
    }

    fn frame_with_body(body: &str) -> Vec<u8> {
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        frame
    }

    fn encode(message: ToolChildMessage) -> Vec<u8> {
        encode_frame(&message).unwrap()
    }

    #[test]
    fn round_trips_every_message_type_through_one_chunked_stream() {
        let samples = samples();
        let seen: BTreeSet<&str> = samples.iter().map(ToolChildMessage::message_type).collect();
        let expected: BTreeSet<&str> = tool_child_message_types().into_iter().collect();
        assert_eq!(seen, expected);
        let stream = concat(&samples.iter().cloned().map(encode).collect::<Vec<_>>());
        let mut decoder = FrameDecoder::new();
        let mut decoded = Vec::new();
        for chunk in stream.chunks(7) {
            decoded.extend(decoder.push(chunk).unwrap());
        }
        decoder.end().unwrap();
        assert_eq!(decoded, samples);
    }

    #[test]
    fn frames_with_a_big_endian_length_prefix_not_ndjson() {
        let frame = encode(
            ServerToChild::Job {
                job_id: "j1".into(),
                kind: "read".into(),
                parent_job_id: None,
                args: Some(json!({"text": "a\nb"})),
                args_ref: None,
            }
            .into(),
        );
        let body_bytes = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(frame.len(), FRAME_HEADER_BYTES + body_bytes);
        assert_ne!(frame.last().copied(), Some(0x0a));
    }

    #[test]
    fn accepts_a_body_of_exactly_the_cap_and_refuses_one_byte_more_on_encode() {
        let overhead = json!({"type": "result", "jobId": "j", "value": ""})
            .to_string()
            .len();
        let fits = "x".repeat(TOOL_CHILD_LIMITS.frame_bytes - overhead);
        let message = |value: &str| -> ToolChildMessage {
            ChildToServer::Result {
                job_id: "j".into(),
                value: Value::String(value.into()),
            }
            .into()
        };
        let frame = encode_frame(&message(&fits)).unwrap();
        assert_eq!(
            FrameDecoder::new().push(&frame).unwrap(),
            vec![message(&fits)]
        );
        assert_eq!(
            codec_error(encode_frame(&message(&format!("{fits}x")))),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
    }

    #[test]
    fn refuses_a_16_mib_plus_1_length_header_before_allocating_its_body_and_stays_failed() {
        let header = ((TOOL_CHILD_LIMITS.frame_bytes + 1) as u32).to_be_bytes();
        let mut decoder = FrameDecoder::new();
        assert_eq!(
            codec_error(decoder.push(&header)),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
        assert_eq!(decoder.buffered_bytes(), 0);
        let shutdown = encode(ServerToChild::Shutdown.into());
        assert_eq!(
            codec_error(decoder.push(&shutdown)),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
    }

    #[test]
    fn reports_a_truncated_stream_as_tool_child_truncated() {
        let frame = encode(ChildToServer::Heartbeat { seq: 1 }.into());
        let mut partial_body = FrameDecoder::new();
        assert!(
            partial_body
                .push(&frame[..frame.len() - 1])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            codec_error(partial_body.end()),
            Some(ToolChildCodecErrorCode::ToolChildTruncated)
        );
        let mut partial_header = FrameDecoder::new();
        partial_header.push(&frame[..2]).unwrap();
        assert_eq!(
            codec_error(partial_header.end()),
            Some(ToolChildCodecErrorCode::ToolChildTruncated)
        );
        let mut clean = FrameDecoder::new();
        clean.push(&frame).unwrap();
        assert_eq!(codec_error(clean.end()), None);
    }

    #[test]
    fn refuses_malformed_frames_instead_of_dropping_them() {
        let cases = [
            "not json".to_owned(),
            json!({"type": "unknown_type"}).to_string(),
            json!({"type": "launch_proof", "launchId": "l", "ackTick": 1}).to_string(),
            json!({"type": "trace", "atMs": 1, "event": "e", "value": {"result": 1}}).to_string(),
            json!({"type": "trace", "atMs": 1, "event": "e", "detail": {"ackTick": 4}}).to_string(),
            json!({"type": "launch", "launchId": "l", "jobId": "j", "origin": "tool", "api": "bun.spawn",
                   "containment": "pid", "lifetime": "owned"})
            .to_string(),
        ];
        for body in cases {
            assert_eq!(
                codec_error(FrameDecoder::new().push(&frame_with_body(&body))),
                Some(ToolChildCodecErrorCode::ToolChildMalformed),
                "{body}"
            );
        }
    }

    #[test]
    fn optional_fields_left_none_are_dropped_and_still_encode() {
        let message: ToolChildMessage = ChildToServer::LaunchDone {
            launch_id: "l1".into(),
            exit_code: None,
            signal: Some("SIGTERM".into()),
        }
        .into();
        let frame = encode(message.clone());
        let decoded = FrameDecoder::new().push(&frame).unwrap();
        assert_eq!(decoded, vec![message]);
        assert!(!String::from_utf8_lossy(&frame[FRAME_HEADER_BYTES..]).contains("exitCode"));
    }

    #[test]
    fn a_job_result_of_null_encodes_as_an_explicit_null_the_decoder_accepts() {
        let decoded = FrameDecoder::new().push(&encode(
            ChildToServer::Result {
                job_id: "j".into(),
                value: Value::Null,
            }
            .into(),
        ));
        assert_eq!(
            decoded.unwrap(),
            vec![ToolChildMessage::from(ChildToServer::Result {
                job_id: "j".into(),
                value: Value::Null
            })]
        );
    }

    #[test]
    fn decodes_10000_x_1kb_burst_frames_in_one_push() {
        let count = 10_000usize;
        let payload = "x".repeat(1024 - 64);
        let mut expected = Vec::with_capacity(count);
        let mut stream = Vec::with_capacity(count * 1024);
        for i in 0..count {
            let msg: ToolChildMessage = ChildToServer::Result {
                job_id: format!("j-{i:05}"),
                value: Value::String(payload.clone()),
            }
            .into();
            let frame = encode_frame(&msg).expect("1kb burst frame encodes");
            stream.extend_from_slice(&frame);
            expected.push(msg);
        }
        let mut decoder = FrameDecoder::new();
        let decoded = decoder.push(&stream).expect("10k burst decodes");
        assert_eq!(decoded.len(), count);
        assert_eq!(decoded, expected);
        assert_eq!(decoder.buffered_bytes(), 0);
        decoder.end().expect("clean EOF after burst");
    }

    #[test]
    fn decodes_1b_3b_7b_trickle_splits_across_header_and_body_boundaries() {
        let messages = samples();
        let stream = concat(
            &messages
                .iter()
                .map(|m| encode_frame(m).expect("sample encodes"))
                .collect::<Vec<_>>(),
        );
        for chunk_size in [1usize, 3, 7] {
            let mut decoder = FrameDecoder::new();
            let mut decoded = Vec::new();
            for chunk in stream.chunks(chunk_size) {
                decoded.extend(decoder.push(chunk).expect("trickle chunk decodes"));
            }
            assert_eq!(decoder.buffered_bytes(), 0, "chunk_size={chunk_size}");
            decoder.end().expect("clean EOF after trickle");
            assert_eq!(decoded, messages, "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn oversized_16mib_plus_1_mid_burst_rejects_and_sticks() {
        let valid_a: ToolChildMessage = ChildToServer::Heartbeat { seq: 1 }.into();
        let valid_b: ToolChildMessage = ChildToServer::Heartbeat { seq: 2 }.into();
        let frame_a = encode_frame(&valid_a).expect("valid_a encodes");
        let frame_b = encode_frame(&valid_b).expect("valid_b encodes");
        let oversized_header = ((TOOL_CHILD_LIMITS.frame_bytes + 1) as u32).to_be_bytes();

        let mut decoder = FrameDecoder::new();
        let first = decoder.push(&frame_a).expect("prior valid push succeeds");
        assert_eq!(first, vec![valid_a]);
        assert_eq!(decoder.buffered_bytes(), 0);

        let mut burst = Vec::new();
        burst.extend_from_slice(&frame_b);
        burst.extend_from_slice(&oversized_header);
        burst.extend_from_slice(&frame_b);

        assert_eq!(
            codec_error(decoder.push(&burst)),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
        assert_eq!(decoder.buffered_bytes(), 0);
        // Sticky error on subsequent push and end.
        assert_eq!(
            codec_error(decoder.push(&frame_b)),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
        assert_eq!(
            codec_error(decoder.end()),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
    }

    #[test]
    fn truncated_stream_eof_reports_exact_progress_and_sticks() {
        let frame = encode_frame(&ChildToServer::Heartbeat { seq: 42 }.into()).expect("encodes");
        let body_len = frame.len() - FRAME_HEADER_BYTES;

        // Complete frame + partial header (2 bytes) in one burst.
        let mut partial_header_after_valid = FrameDecoder::new();
        let mut combined = frame.clone();
        combined.extend_from_slice(&frame[..2]);
        let decoded = partial_header_after_valid
            .push(&combined)
            .expect("valid frame decodes with trailing partial header");
        assert_eq!(decoded.len(), 1);
        assert_eq!(partial_header_after_valid.buffered_bytes(), 2);
        let err = partial_header_after_valid
            .end()
            .expect_err("truncated header fails on end");
        assert_eq!(err.code, ToolChildCodecErrorCode::ToolChildTruncated);
        assert!(err.message.contains("2 of 4 bytes"), "{}", err.message);
        assert_eq!(
            codec_error(partial_header_after_valid.push(&frame)),
            Some(ToolChildCodecErrorCode::ToolChildTruncated)
        );

        // Header-only (4 bytes, 0 body bytes).
        let mut header_only = FrameDecoder::new();
        assert!(
            header_only
                .push(&frame[..FRAME_HEADER_BYTES])
                .expect("header only ok until EOF")
                .is_empty()
        );
        assert_eq!(header_only.buffered_bytes(), 0);
        let err = header_only.end().expect_err("header only fails on end");
        assert_eq!(err.code, ToolChildCodecErrorCode::ToolChildTruncated);
        assert!(
            err.message.contains(&format!("0 of {body_len} bytes")),
            "{}",
            err.message
        );
        assert_eq!(
            codec_error(header_only.end()),
            Some(ToolChildCodecErrorCode::ToolChildTruncated)
        );
    }

    #[test]
    fn malformed_json_mid_burst_triggers_sticky_failure() {
        let valid_1: ToolChildMessage = ChildToServer::Heartbeat { seq: 10 }.into();
        let valid_2: ToolChildMessage = ChildToServer::Heartbeat { seq: 11 }.into();
        let valid_3: ToolChildMessage = ChildToServer::Heartbeat { seq: 12 }.into();
        let frame_1 = encode_frame(&valid_1).expect("f1");
        let frame_2 = encode_frame(&valid_2).expect("f2");
        let frame_3 = encode_frame(&valid_3).expect("f3");

        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&frame_1).expect("f1 ok"), vec![valid_1]);

        let mut bad_burst = Vec::new();
        bad_burst.extend_from_slice(&frame_2);
        bad_burst.extend_from_slice(&frame_with_body("{not valid json"));
        bad_burst.extend_from_slice(&frame_3);

        assert_eq!(
            codec_error(decoder.push(&bad_burst)),
            Some(ToolChildCodecErrorCode::ToolChildMalformed)
        );
        assert_eq!(decoder.buffered_bytes(), 0);
        assert_eq!(
            codec_error(decoder.push(&frame_3)),
            Some(ToolChildCodecErrorCode::ToolChildMalformed)
        );
        assert_eq!(
            codec_error(decoder.end()),
            Some(ToolChildCodecErrorCode::ToolChildMalformed)
        );

        // Zero-length body mid-burst is also malformed and sticky.
        let mut zero_len_decoder = FrameDecoder::new();
        let mut zero_burst = frame_2.clone();
        zero_burst.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            codec_error(zero_len_decoder.push(&zero_burst)),
            Some(ToolChildCodecErrorCode::ToolChildMalformed)
        );
        assert_eq!(
            codec_error(zero_len_decoder.end()),
            Some(ToolChildCodecErrorCode::ToolChildMalformed)
        );
    }

    #[test]
    fn encode_frame_validation_matches_is_tool_child_message_parity() {
        const MAX_SAFE: u64 = 9_007_199_254_740_991;
        const OVER_SAFE: u64 = MAX_SAFE + 1;

        let bad_refs = vec![
            PayloadRef {
                ref_id: "".into(),
                ..a_ref()
            },
            PayloadRef {
                ref_id: "a".repeat(65),
                ..a_ref()
            },
            PayloadRef {
                ref_id: "../escape".into(),
                ..a_ref()
            },
            PayloadRef {
                sha256: "A".repeat(64),
                ..a_ref()
            },
            PayloadRef {
                sha256: "a".repeat(63),
                ..a_ref()
            },
            PayloadRef {
                generation: OVER_SAFE,
                ..a_ref()
            },
            PayloadRef {
                bytes: OVER_SAFE,
                ..a_ref()
            },
        ];

        let boundary_good_ref = PayloadRef {
            ref_id: "a".repeat(64),
            generation: MAX_SAFE,
            bytes: MAX_SAFE,
            sha256: "0123456789abcdef".repeat(4),
        };

        let mut cases: Vec<ToolChildMessage> = samples();
        cases.push(
            ChildToServer::ResultRef {
                job_id: "j".into(),
                r#ref: boundary_good_ref.clone(),
            }
            .into(),
        );
        cases.push(
            ChildToServer::Batch {
                job_id: "j".into(),
                done: true,
                entries: vec![crate::protocol::ParsedEntryMeta {
                    id: "e".into(),
                    parent_id: None,
                    line_offset: MAX_SAFE,
                    line_bytes: MAX_SAFE,
                    line_delta: -(MAX_SAFE as i64),
                    entry: None,
                }],
            }
            .into(),
        );

        for bad_ref in &bad_refs {
            cases.push(
                ServerToChild::Job {
                    job_id: "j".into(),
                    kind: "read".into(),
                    parent_job_id: None,
                    args: None,
                    args_ref: Some(bad_ref.clone()),
                }
                .into(),
            );
            cases.push(
                ServerToChild::HostReply {
                    call_id: "c".into(),
                    value: None,
                    value_ref: Some(bad_ref.clone()),
                    error: None,
                }
                .into(),
            );
            cases.push(
                ChildToServer::ResultRef {
                    job_id: "j".into(),
                    r#ref: bad_ref.clone(),
                }
                .into(),
            );
            cases.push(
                ChildToServer::HostCall {
                    call_id: "c".into(),
                    job_id: "j".into(),
                    kind: HostCallKind::Tool,
                    name: Some("read".into()),
                    args: None,
                    args_ref: Some(bad_ref.clone()),
                }
                .into(),
            );
            cases.push(
                ChildToServer::Update {
                    job_id: "j".into(),
                    seq: 1,
                    value: None,
                    value_ref: Some(bad_ref.clone()),
                }
                .into(),
            );
        }

        // Invalid Batch ParsedEntryMeta safe-integer bounds.
        for (line_offset, line_bytes, line_delta) in [
            (OVER_SAFE, 1, 0),
            (1, OVER_SAFE, 0),
            (1, 1, OVER_SAFE as i64),
            (1, 1, -(OVER_SAFE as i64)),
        ] {
            cases.push(
                ChildToServer::Batch {
                    job_id: "j".into(),
                    done: false,
                    entries: vec![crate::protocol::ParsedEntryMeta {
                        id: "e".into(),
                        parent_id: None,
                        line_offset,
                        line_bytes,
                        line_delta,
                        entry: None,
                    }],
                }
                .into(),
            );
        }

        // Invalid TraceDetail reserved keys and non-primitive values.
        for reserved in crate::protocol::TRACE_RESERVED_KEYS {
            let mut map = serde_json::Map::new();
            map.insert(reserved.to_owned(), Value::String("x".into()));
            cases.push(
                ChildToServer::Trace {
                    at_ms: 1,
                    event: "e".into(),
                    detail: Some(map),
                }
                .into(),
            );
        }
        for bad_val in [Value::Null, json!([1]), json!({"nested": true})] {
            let mut map = serde_json::Map::new();
            map.insert("ok".to_owned(), bad_val);
            cases.push(
                ChildToServer::Trace {
                    at_ms: 1,
                    event: "e".into(),
                    detail: Some(map),
                }
                .into(),
            );
        }

        for msg in &cases {
            let value = serde_json::to_value(msg).expect("serializes to Value");
            let guard_ok = is_tool_child_message(&value);
            let encoded = encode_frame(msg);
            assert_eq!(
                encoded.is_ok(),
                guard_ok,
                "parity mismatch for message: {value}"
            );
            if !guard_ok {
                assert_eq!(
                    codec_error(encoded),
                    Some(ToolChildCodecErrorCode::ToolChildEncodeInvalid)
                );
            }
        }

        // Oversized + invalid preserves ToolChildFrameTooLarge precedence.
        let mut bad_detail = serde_json::Map::new();
        bad_detail.insert("result".to_owned(), Value::String("nope".into()));
        let oversized_invalid: ToolChildMessage = ChildToServer::Trace {
            at_ms: 1,
            event: "e".repeat(TOOL_CHILD_LIMITS.frame_bytes),
            detail: Some(bad_detail),
        }
        .into();
        assert_eq!(
            codec_error(encode_frame(&oversized_invalid)),
            Some(ToolChildCodecErrorCode::ToolChildFrameTooLarge)
        );
    }

    #[test]
    #[ignore = "manual release benchmark"]
    fn bench_codec_throughput() {
        use std::hint::black_box;
        use std::time::Instant;

        let make_1kb_frame = |idx: usize| -> Vec<u8> {
            let payload_len = 1024 - 64;
            let msg: ToolChildMessage = ChildToServer::Result {
                job_id: format!("j-{idx:05}"),
                value: Value::String("x".repeat(payload_len)),
            }
            .into();
            encode_frame(&msg).expect("1kb frame encodes")
        };

        let make_burst = |count: usize| -> Vec<u8> {
            let mut stream = Vec::with_capacity(count * 1024);
            for i in 0..count {
                stream.extend_from_slice(&make_1kb_frame(i));
            }
            stream
        };

        let run_decode = |label: &str, count: usize, iters: usize| {
            let stream = make_burst(count);
            // Warmup
            {
                let mut dec = FrameDecoder::new();
                let msgs = dec.push(black_box(&stream)).expect("decode warmup");
                assert_eq!(msgs.len(), count);
                black_box(msgs);
            }
            let start = Instant::now();
            for _ in 0..iters {
                let mut dec = FrameDecoder::new();
                let msgs = dec.push(black_box(&stream)).expect("decode bench");
                assert_eq!(msgs.len(), count);
                black_box(msgs);
            }
            let avg_us = start.elapsed().as_secs_f64() * 1_000_000.0 / (iters as f64);
            println!(
                "BENCH {label}: stream_bytes={} frames={count} iters={iters} avg={avg_us:.2}us ({:.3}ms)",
                stream.len(),
                avg_us / 1000.0
            );
        };

        let run_encode = |label: &str, payload_bytes: usize, iters: usize| {
            let msg: ToolChildMessage = ChildToServer::Result {
                job_id: "j-bench".into(),
                value: Value::String("a".repeat(payload_bytes)),
            }
            .into();
            // Warmup
            let warm = encode_frame(black_box(&msg)).expect("encode warmup");
            let frame_len = warm.len();
            black_box(warm);

            let start = Instant::now();
            for _ in 0..iters {
                let out = encode_frame(black_box(&msg)).expect("encode bench");
                black_box(out);
            }
            let avg_us = start.elapsed().as_secs_f64() * 1_000_000.0 / (iters as f64);
            println!(
                "BENCH {label}: frame_bytes={frame_len} iters={iters} avg={avg_us:.2}us ({:.3}ms)",
                avg_us / 1000.0
            );
        };

        run_decode("decode_100kb_burst", 100, 50);
        run_decode("decode_1mb_burst", 1_000, 10);
        run_decode("decode_10mb_burst", 10_000, 3);
        run_encode("encode_10kb", 10 * 1024, 500);
        run_encode("encode_10mb", 10 * 1024 * 1024, 10);
    }
}
