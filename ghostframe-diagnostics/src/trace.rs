// SPDX-License-Identifier: MIT OR Apache-2.0
//! Input-to-display trace model, IDs and client-anchored OTLP span assembly.
//!
//! The plain schema types live in `ghostframe-client-core::trace` so the
//! browser client can share exactly the same definitions without depending on
//! this crate's bundle/OTel tooling. This module re-exports them and adds the
//! server-side record and the client-anchored span layout.

pub use ghostframe_client_core::trace::{
    ClientStages, FixedRing, SERVER_TRACE_RING_CAPACITY, TRACE_RING_CAPACITY, TraceCodec,
    TraceDecoder, TraceRing, TraceSample, span_id_for, trace_id_for,
};
pub use ghostframe_protocol::trace::{
    ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
};

use crate::otel::{AttrValue, KeyValue, SpanEvent, SpanRecord};
use std::fs::File;
use std::io::{self, Read};

const ROOT_NAME: &str = "ghostframe.input_to_display";
const STAGE_CLIENT_CAPTURE: u8 = 1;
const STAGE_CLIENT_SEND: u8 = 2;
const STAGE_SERVER_INJECT: u8 = 3;
const STAGE_SERVER_WAIT: u8 = 4;
const STAGE_SERVER_CAPTURE: u8 = 5;
const STAGE_SERVER_ANALYZE: u8 = 6;
const STAGE_SERVER_ENCODE: u8 = 7;
const STAGE_SERVER_PACK_SEND: u8 = 8;
const STAGE_TRANSPORT_GAP: u8 = 9;
const STAGE_CLIENT_RECEIVE: u8 = 10;
const STAGE_CLIENT_DECODE: u8 = 11;
const STAGE_CLIENT_RENDER: u8 = 12;
const STAGE_CLIENT_PRESENT: u8 = 13;
const STAGE_CLIENT_DECODE_QUEUE: u8 = 14;

fn int_attr(key: &str, value: i64) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AttrValue::Int(value),
    }
}

fn str_attr(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AttrValue::String(value.to_string()),
    }
}

fn bool_attr(key: &str, value: bool) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AttrValue::Bool(value),
    }
}

fn trace_event_kind_name(kind: TraceEventKind) -> &'static str {
    match kind {
        TraceEventKind::Ack => "ack",
        TraceEventKind::Loss => "loss",
        TraceEventKind::Retransmit => "retransmit",
        TraceEventKind::FecRepair => "fec_repair",
        TraceEventKind::FecRecovered => "fec_recovered",
        TraceEventKind::FecDeclined => "fec_declined",
        TraceEventKind::ContentRejected => "content_rejected",
    }
}

fn attach_server_events(
    spans: &mut [SpanRecord],
    events: &[ServerTraceEvent],
    capture_wait_us: u32,
    root_start: u64,
    root_end: u64,
) {
    if events.is_empty() {
        return;
    }
    let Some(target) = spans
        .iter()
        .position(|span| span.name == "server.frame.pack_send")
        .or_else(|| spans.iter().position(|span| span.name == "transport.gap"))
        .or_else(|| (!spans.is_empty()).then_some(0))
    else {
        return;
    };
    let frame_start = root_start
        .saturating_add(u64::from(capture_wait_us).saturating_mul(1_000))
        .min(root_end);
    let span_events = events
        .iter()
        .map(|event| {
            let suffix = trace_event_kind_name(event.kind);
            let offset_ns = u64::from(event.offset_us).saturating_mul(1_000);
            let time_unix_nano = frame_start
                .saturating_add(offset_ns)
                .clamp(root_start, root_end);
            let mut attributes = vec![
                str_attr("ghostframe.event", suffix),
                int_attr("ghostframe.offset_us", i64::from(event.offset_us)),
            ];
            if let Some(bundle_seq) = event.bundle_seq {
                attributes.push(int_attr("bundle_seq", i64::from(bundle_seq)));
            }
            if let Some(reason) = event.reason {
                attributes.push(int_attr("reason", i64::from(reason)));
            }
            if let Some(block_id) = event.block_id {
                attributes.push(int_attr("block_id", i64::from(block_id)));
            }
            if let Some(block_k) = event.block_k {
                attributes.push(int_attr("block_k", i64::from(block_k)));
            }
            if let Some(block_r) = event.block_r {
                attributes.push(int_attr("block_r", i64::from(block_r)));
            }
            if event.late {
                attributes.push(bool_attr("late", true));
            }
            if event.complete {
                attributes.push(bool_attr("complete", true));
            }
            SpanEvent {
                time_unix_nano,
                name: format!("ghostframe.server.{suffix}"),
                attributes,
            }
        })
        .collect::<Vec<_>>();
    spans[target].events.extend(span_events);
}

fn stage_attr(name: &str) -> KeyValue {
    str_attr("ghostframe.stage", name)
}

/// Read 16 random bytes for this bundle's ephemeral trace-ID salt.
///
/// The salt is never stored in the bundle or reused between bundles; it only
/// keeps equally-keyed traces from different bundles from sharing an ID.
pub fn bundle_salt() -> io::Result<[u8; 16]> {
    let mut salt = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut salt)?;
    Ok(salt)
}

/// Counts from joining client trace samples with server trace records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TraceJoinStats {
    /// Number of client-anchored traces assembled (one per client sample).
    pub traces: usize,
    /// Client samples that also had a matching server trace record.
    pub joined: usize,
    /// Client samples assembled without a server trace record.
    pub client_only: usize,
    /// Server trace records skipped because no client sample matched them.
    pub server_only: usize,
}

/// Assemble the client-anchored OTLP spans for one echoed input.
///
/// The root starts at `anchor_unix_nano` and lasts `sample.total_us`. Only
/// stages with a measured duration get a span; missing optional server stages
/// are omitted rather than zero-filled. The unsplit network/client remainder
/// is one `transport.gap` span so children exactly cover the root within the
/// microsecond arithmetic of the echo.
///
/// `input_us` (when measured) is exported as `server.input.receive_inject`
/// before `server.capture.wait`; like post-echo pack/send stages it sits
/// outside the echo's `server_us` and reduces `transport.gap` instead of
/// changing the echo attributes. Producer capture (`capture_done_us`) is
/// clipped to the echo wait it overlaps and split out once, so it is never
/// counted twice and the event anchor stays at the end of `stages[0]`.
///
/// Callers assembling a bundle should pass a per-bundle ephemeral salt via
/// [`client_anchored_spans_with_salt`] or [`build_traces`].
pub fn client_anchored_spans(
    sample: &TraceSample,
    server: Option<&ServerTraceEntry>,
    anchor_unix_nano: u64,
) -> Vec<SpanRecord> {
    let mut salt = [0u8; 16];
    let anchor_bytes = anchor_unix_nano.to_le_bytes();
    salt[..8].copy_from_slice(&anchor_bytes);
    salt[8..].copy_from_slice(&anchor_bytes);
    client_anchored_spans_with_salt(sample, server, anchor_unix_nano, salt)
}

/// Like [`client_anchored_spans`] but with an explicit ephemeral bundle salt
/// used to derive the trace ID (`trace_id_for(salt, frame_seq, input_echo)`).
pub fn client_anchored_spans_with_salt(
    sample: &TraceSample,
    server: Option<&ServerTraceEntry>,
    anchor_unix_nano: u64,
    salt: [u8; 16],
) -> Vec<SpanRecord> {
    let total_ns = u64::from(sample.total_us).saturating_mul(1_000);
    let root_end = anchor_unix_nano.saturating_add(total_ns);
    let trace_id = trace_id_for(salt, sample.frame_seq, sample.input_echo);
    let root_id = span_id_for(trace_id, 0);
    let network_client_us = sample.total_us.saturating_sub(sample.server_us);
    let root_attributes = vec![
        str_attr("ghostframe.clock", "client_anchored"),
        int_attr("ghostframe.echo_source", i64::from(sample.echo_source)),
        int_attr("ghostframe.server_us", i64::from(sample.server_us)),
        int_attr("ghostframe.network_client_us", i64::from(network_client_us)),
        int_attr("ghostframe.total_us", i64::from(sample.total_us)),
        int_attr("ghostframe.frame_seq", i64::from(sample.frame_seq)),
        int_attr("ghostframe.input_echo", i64::from(sample.input_echo)),
    ];

    let mut spans = Vec::new();
    spans.push(SpanRecord {
        trace_id,
        span_id: root_id,
        parent_span_id: None,
        name: ROOT_NAME.to_string(),
        start_unix_nano: anchor_unix_nano,
        end_unix_nano: root_end,
        attributes: root_attributes,
        events: Vec::new(),
    });

    let mut cursor = anchor_unix_nano;
    let push = |spans: &mut Vec<SpanRecord>,
                cursor: &mut u64,
                name: &'static str,
                stage: u8,
                duration_us: u32,
                attrs: Vec<KeyValue>| {
        if duration_us == 0 || *cursor >= root_end {
            return;
        }
        let duration_ns = u64::from(duration_us).saturating_mul(1_000);
        let start = *cursor;
        let end = start.saturating_add(duration_ns).min(root_end);
        if end <= start {
            return;
        }
        spans.push(SpanRecord {
            trace_id,
            span_id: span_id_for(trace_id, stage),
            parent_span_id: Some(root_id),
            name: name.to_string(),
            start_unix_nano: start,
            end_unix_nano: end,
            attributes: attrs,
            events: Vec::new(),
        });
        *cursor = end;
    };

    // Client input marks are not measured yet in phase 1; when added they use
    // the same stage IDs without changing the frozen schema.
    let _ = (
        STAGE_CLIENT_CAPTURE,
        STAGE_CLIENT_SEND,
        STAGE_CLIENT_RECEIVE,
        STAGE_CLIENT_DECODE,
    );

    let record = server.map(|entry| &entry.record);
    let input_us = record.and_then(|record| record.input_us).unwrap_or(0);
    push(
        &mut spans,
        &mut cursor,
        "server.input.receive_inject",
        STAGE_SERVER_INJECT,
        input_us,
        vec![stage_attr("input.receive_inject")],
    );

    // The producer's capture interval ends before the bridge's capture-start
    // mark, so `stages[0]` (injection to that mark) already overlaps it.
    // Split the same echo wait into unoverlapped wait + at most the producer's
    // measured capture, keeping the echo total exact and the frame's
    // processing start (and event anchor) at root + `stages[0]`.
    let producer_capture_us = record
        .and_then(|record| record.capture_done_us)
        .unwrap_or(0)
        .min(sample.stages[0]);
    let capture_wait_us = sample.stages[0].saturating_sub(producer_capture_us);
    push(
        &mut spans,
        &mut cursor,
        "server.capture.wait",
        STAGE_SERVER_WAIT,
        capture_wait_us,
        vec![stage_attr("capture.wait")],
    );

    let fine_stages = record.filter(|record| {
        record.capture_done_us.is_some()
            || record.analyze_us.is_some()
            || record.encode_us.is_some()
            || record.pack_us.is_some()
            || record.send_us.is_some()
    });
    if let Some(record) = fine_stages {
        push(
            &mut spans,
            &mut cursor,
            "server.frame.capture",
            STAGE_SERVER_CAPTURE,
            producer_capture_us,
            vec![stage_attr("frame.capture")],
        );
        push(
            &mut spans,
            &mut cursor,
            "server.frame.analyze",
            STAGE_SERVER_ANALYZE,
            record.analyze_us.unwrap_or(0),
            vec![stage_attr("frame.analyze")],
        );
        push(
            &mut spans,
            &mut cursor,
            "server.frame.encode",
            STAGE_SERVER_ENCODE,
            record.encode_us.unwrap_or(0),
            vec![stage_attr("frame.encode")],
        );
        let pack_send = record
            .pack_us
            .unwrap_or(0)
            .saturating_add(record.send_us.unwrap_or(0));
        push(
            &mut spans,
            &mut cursor,
            "server.frame.pack_send",
            STAGE_SERVER_PACK_SEND,
            pack_send,
            vec![stage_attr("frame.pack_send")],
        );
    } else {
        // The existing two-bucket echo stage: capture start to FRAME_INFO
        // built, covering capture through pack until finer stages exist.
        push(
            &mut spans,
            &mut cursor,
            "server.frame.capture",
            STAGE_SERVER_CAPTURE,
            sample.stages[1],
            vec![stage_attr("frame.capture")],
        );
    }

    // Build the measured client stages in timeline order. They are laid out
    // backwards from the root end so later stages keep their measured length
    // when the echo window is shorter than their sum; the earliest stages are
    // clipped (and the root flagged) in that case.
    let client_specs: Vec<(&'static str, u8, &'static str, Option<u32>)> = vec![
        (
            "client.transport.receive",
            STAGE_CLIENT_RECEIVE,
            "receive",
            sample.client.receive_us,
        ),
        (
            "client.decode.queue",
            STAGE_CLIENT_DECODE_QUEUE,
            "decode_queue",
            sample.client.decode_queue_us,
        ),
        (
            "client.decode",
            STAGE_CLIENT_DECODE,
            "decode",
            sample.client.decode_us,
        ),
        (
            "client.render",
            STAGE_CLIENT_RENDER,
            "render",
            sample.client.render_us,
        ),
        (
            "client.present",
            STAGE_CLIENT_PRESENT,
            "present",
            sample.client.present_us,
        ),
    ];
    let requested_client_ns: u64 = client_specs
        .iter()
        .filter_map(|(_, _, _, duration)| *duration)
        .map(|duration| u64::from(duration).saturating_mul(1_000))
        .sum();
    let has_client_stage = client_specs
        .iter()
        .any(|(_, _, _, duration)| duration.is_some_and(|d| d > 0));
    let mut clipped = false;
    let mut placed: Vec<(&'static str, u8, &'static str, u64, u64)> = Vec::new();
    if has_client_stage {
        let floor = cursor;
        let mut tail_end = root_end;
        if requested_client_ns > root_end.saturating_sub(floor) {
            clipped = true;
        }
        for (name, stage, attr, duration) in client_specs.iter().rev() {
            let Some(duration) = duration.filter(|d| *d > 0) else {
                continue;
            };
            let want = u64::from(duration).saturating_mul(1_000);
            let space = tail_end.saturating_sub(floor);
            let take = want.min(space);
            if take < want {
                clipped = true;
            }
            if take > 0 {
                let start = tail_end.saturating_sub(take);
                placed.push((name, *stage, *attr, start, tail_end));
                tail_end = start;
            }
        }
        placed.reverse();
    }

    if has_client_stage {
        let first_start = placed
            .first()
            .map_or(root_end, |(_, _, _, start, _)| *start);
        let gap_ns = first_start.saturating_sub(cursor);
        let gap_span_us = (gap_ns / 1_000).min(u64::from(u32::MAX)) as u32;
        if gap_span_us > 0 {
            push(
                &mut spans,
                &mut cursor,
                "transport.gap",
                STAGE_TRANSPORT_GAP,
                gap_span_us,
                vec![stage_attr("transport.gap")],
            );
        }
        for (name, stage, stage_label, start, end) in placed {
            let mut attrs = vec![stage_attr(stage_label)];
            if sample.client.codec != TraceCodec::Unknown {
                attrs.push(str_attr("ghostframe.codec", sample.client.codec.as_str()));
            }
            if matches!(name, "client.decode.queue" | "client.decode")
                && sample.client.decoder != TraceDecoder::Unknown
            {
                attrs.push(str_attr(
                    "ghostframe.decoder",
                    sample.client.decoder.as_str(),
                ));
            }
            if name == "client.present"
                && let Some(latch_us) = sample.client.present_latch_us
            {
                attrs.push(int_attr("ghostframe.present_latch_us", i64::from(latch_us)));
            }
            spans.push(SpanRecord {
                trace_id,
                span_id: span_id_for(trace_id, stage),
                parent_span_id: Some(root_id),
                name: name.to_string(),
                start_unix_nano: start,
                end_unix_nano: end,
                attributes: attrs,
                events: Vec::new(),
            });
        }
    } else {
        let gap_us = ((root_end.saturating_sub(cursor)) / 1_000).min(u64::from(u32::MAX)) as u32;
        push(
            &mut spans,
            &mut cursor,
            "transport.gap",
            STAGE_TRANSPORT_GAP,
            gap_us,
            vec![stage_attr("transport.gap")],
        );
    }

    if clipped && let Some(root) = spans.first_mut() {
        root.attributes
            .push(bool_attr("ghostframe.timing_clipped", true));
    }

    if let Some(entry) = server {
        attach_server_events(
            &mut spans,
            &entry.events,
            sample.stages[0],
            anchor_unix_nano,
            root_end,
        );
    }

    spans
}

/// Join client trace samples with matching server trace records and build
/// client-anchored spans for every client sample.
///
/// The join key is `(frame_seq, input_echo)`. Client samples are
/// authoritative for the echo totals and are each assembled into one trace;
/// when a server record matches, its measured fine stages are included. A
/// server record with no matching client sample is skipped (no trace is
/// fabricated without a client total). Each trace ends at `anchor_unix_nano`
/// (the bundle's creation time); its root starts `total_us` earlier.
pub fn build_traces(
    salt: [u8; 16],
    anchor_unix_nano: u64,
    client_samples: &[TraceSample],
    server_entries: &[ServerTraceEntry],
) -> Vec<SpanRecord> {
    build_traces_with_stats(salt, anchor_unix_nano, client_samples, server_entries).0
}

/// [`build_traces`] plus the join counts used for manifest notes.
pub fn build_traces_with_stats(
    salt: [u8; 16],
    anchor_unix_nano: u64,
    client_samples: &[TraceSample],
    server_entries: &[ServerTraceEntry],
) -> (Vec<SpanRecord>, TraceJoinStats) {
    let mut matched = vec![false; server_entries.len()];
    let mut spans = Vec::new();
    let mut stats = TraceJoinStats::default();
    for sample in client_samples {
        let mut server = None;
        for (index, entry) in server_entries.iter().enumerate() {
            if !matched[index]
                && entry.record.frame_seq == sample.frame_seq
                && entry.record.input_echo == sample.input_echo
            {
                matched[index] = true;
                server = Some(entry);
                break;
            }
        }
        stats.traces += 1;
        if server.is_some() {
            stats.joined += 1;
        } else {
            stats.client_only += 1;
        }
        let duration_ns = u64::from(sample.total_us).saturating_mul(1_000);
        let start = anchor_unix_nano.saturating_sub(duration_ns);
        spans.extend(client_anchored_spans_with_salt(sample, server, start, salt));
    }
    stats.server_only = matched.iter().filter(|matched| !**matched).count();
    (spans, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TraceSample {
        TraceSample {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            total_us: 1_000,
            server_us: 300,
            stages: [100, 200],
            captured_at_us: 1_000,
            presented_at_us: 2_000,
            client: Default::default(),
        }
    }

    #[test]
    fn fixed_ring_wraps_bounds_and_clears() {
        let mut ring = FixedRing::new(3);
        assert_eq!(ring.len(), 0);
        assert!(ring.is_empty());
        for i in 0..5 {
            ring.push(i);
        }
        assert_eq!(ring.len(), 3, "bounded to capacity");
        assert_eq!(ring.as_slice(), &[2, 3, 4], "oldest dropped first");
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![2, 3, 4]);
        assert_eq!(ring.capacity(), 3);
        ring.clear();
        assert_eq!(ring.len(), 0);
        assert!(ring.as_slice().is_empty());
        let mut zero = FixedRing::new(0);
        zero.push(1);
        assert_eq!(zero.len(), 0);
    }

    #[test]
    fn trace_ids_are_deterministic_nonzero_and_span_ids_distinct() {
        let salt = [7u8; 16];
        let a = trace_id_for(salt, 1, 2);
        let b = trace_id_for(salt, 1, 2);
        let c = trace_id_for(salt, 1, 3);
        assert_eq!(a, b);
        assert_ne!(a, [0u8; 16]);
        assert_ne!(a, c);
        let root = span_id_for(a, 0);
        let child = span_id_for(a, 1);
        assert_ne!(root, [0u8; 8]);
        assert_ne!(child, [0u8; 8]);
        assert_ne!(root, child);
        assert_eq!(span_id_for(a, 1), child);
    }

    #[test]
    fn client_anchored_spans_cover_root_and_preserve_attributes() {
        let anchor = 1_700_000_000_000_000_000u64;
        let spans = client_anchored_spans(&sample(), None, anchor);
        let root = &spans[0];
        assert_eq!(root.name, "ghostframe.input_to_display");
        assert_eq!(root.start_unix_nano, anchor);
        assert_eq!(root.end_unix_nano, anchor + 1_000_000);
        assert_eq!(root.parent_span_id, None);
        assert_eq!(root.span_id, span_id_for(root.trace_id, 0));
        assert_ne!(root.trace_id, [0u8; 16]);
        let attrs: std::collections::HashMap<&str, &AttrValue> = root
            .attributes
            .iter()
            .map(|a| (a.key.as_str(), &a.value))
            .collect();
        assert_eq!(attrs["ghostframe.echo_source"], &AttrValue::Int(0));
        assert_eq!(attrs["ghostframe.server_us"], &AttrValue::Int(300));
        assert_eq!(attrs["ghostframe.network_client_us"], &AttrValue::Int(700));
        assert_eq!(attrs["ghostframe.total_us"], &AttrValue::Int(1_000));
        assert_eq!(attrs["ghostframe.frame_seq"], &AttrValue::Int(42));
        assert_eq!(attrs["ghostframe.input_echo"], &AttrValue::Int(1_000));
        assert_eq!(
            attrs["ghostframe.clock"],
            &AttrValue::String("client_anchored".into())
        );
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "ghostframe.input_to_display",
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap"
            ]
        );
        let server_sum: u64 = spans
            .iter()
            .filter(|s| s.name.starts_with("server."))
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(server_sum, 300);
        for span in &spans[1..] {
            assert_eq!(span.trace_id, root.trace_id);
            assert_eq!(span.parent_span_id, Some(root.span_id));
            assert_ne!(span.span_id, root.span_id);
            assert_eq!(span.span_id, span_id_for(root.trace_id, stage_of(span)));
            assert!(span.start_unix_nano >= root.start_unix_nano);
            assert!(span.end_unix_nano <= root.end_unix_nano);
            assert!(span.end_unix_nano > span.start_unix_nano);
        }
        let children_sum: u64 = spans[1..]
            .iter()
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(children_sum, 1_000);
    }

    fn stage_of(span: &SpanRecord) -> u8 {
        match span.name.as_str() {
            "server.input.receive_inject" => STAGE_SERVER_INJECT,
            "server.capture.wait" => STAGE_SERVER_WAIT,
            "server.frame.capture" => STAGE_SERVER_CAPTURE,
            "server.frame.analyze" => STAGE_SERVER_ANALYZE,
            "server.frame.encode" => STAGE_SERVER_ENCODE,
            "server.frame.pack_send" => STAGE_SERVER_PACK_SEND,
            "transport.gap" => STAGE_TRANSPORT_GAP,
            _ => 255,
        }
    }

    #[test]
    fn optional_server_stages_are_used_when_present_and_missing_ones_omitted() {
        let anchor = 5_000_000u64;
        let record = ServerTraceRecord {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            capture_us: 123,
            stages: [100, 200],
            capture_done_us: Some(50),
            analyze_us: Some(30),
            encode_us: Some(90),
            pack_us: Some(30),
            send_us: None,
            bundle_seq: Some(7),
            input_us: None,
        };
        let entry = ServerTraceEntry::new(record);
        let spans = client_anchored_spans(&sample(), Some(&entry), anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "ghostframe.input_to_display",
                "server.capture.wait",
                "server.frame.capture",
                "server.frame.analyze",
                "server.frame.encode",
                "server.frame.pack_send",
                "transport.gap"
            ]
        );
        let server_sum: u64 = spans
            .iter()
            .filter(|s| s.name.starts_with("server."))
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(
            server_sum,
            50 + 50 + 30 + 90 + 30,
            "producer capture is split out of the echo wait once"
        );
        let wait = spans
            .iter()
            .find(|s| s.name == "server.capture.wait")
            .unwrap();
        let capture = spans
            .iter()
            .find(|s| s.name == "server.frame.capture")
            .unwrap();
        assert_eq!((wait.end_unix_nano - wait.start_unix_nano) / 1_000, 50);
        assert_eq!(
            (capture.end_unix_nano - capture.start_unix_nano) / 1_000,
            50
        );
        assert_eq!(capture.start_unix_nano, wait.end_unix_nano);

        let mut partial = record;
        partial.capture_done_us = None;
        partial.analyze_us = None;
        partial.encode_us = None;
        partial.pack_us = None;
        partial.send_us = Some(40);
        let partial_entry = ServerTraceEntry::new(partial);
        let spans = client_anchored_spans(&sample(), Some(&partial_entry), anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "ghostframe.input_to_display",
                "server.capture.wait",
                "server.frame.pack_send",
                "transport.gap"
            ],
            "unknown stages are omitted, not zero-filled"
        );
        let root = &spans[0];
        for span in &spans {
            assert!(span.end_unix_nano <= root.end_unix_nano);
            assert!(span.start_unix_nano >= root.start_unix_nano);
        }
    }

    #[test]
    fn spans_are_deterministic_for_the_same_sample_and_anchor() {
        let anchor = 9_000_000;
        let a = client_anchored_spans(&sample(), None, anchor);
        let b = client_anchored_spans(&sample(), None, anchor);
        assert_eq!(a, b);
        let names: Vec<&str> = a.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"server.capture.wait"));
        assert!(names.contains(&"server.frame.capture"));
        assert!(names.contains(&"transport.gap"));
        for span in &a {
            assert_ne!(span.trace_id, [0u8; 16]);
            assert_ne!(span.span_id, [0u8; 8]);
            if span.name != ROOT_NAME {
                assert!(
                    span.attributes
                        .iter()
                        .any(|attr| attr.key == "ghostframe.stage"),
                    "child stage attribute missing on {}",
                    span.name
                );
            }
        }
    }

    fn joined_sample() -> TraceSample {
        TraceSample {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            total_us: 1_000,
            server_us: 500,
            stages: [300, 200],
            captured_at_us: 1_000,
            presented_at_us: 2_000,
            client: Default::default(),
        }
    }

    fn joined_record() -> ServerTraceRecord {
        ServerTraceRecord {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            capture_us: 123,
            stages: [300, 200],
            capture_done_us: Some(50),
            analyze_us: Some(30),
            encode_us: Some(90),
            pack_us: Some(20),
            send_us: Some(10),
            bundle_seq: Some(7),
            input_us: None,
        }
    }

    #[test]
    fn events_attach_as_allowlisted_span_events_and_preserve_echo_totals() {
        let entry = ServerTraceEntry {
            record: joined_record(),
            events: vec![
                ServerTraceEvent {
                    kind: TraceEventKind::Loss,
                    offset_us: 40,
                    bundle_seq: Some(7),
                    reason: Some(1),
                    ..Default::default()
                },
                ServerTraceEvent {
                    kind: TraceEventKind::Ack,
                    offset_us: 80,
                    bundle_seq: Some(7),
                    late: true,
                    complete: true,
                    ..Default::default()
                },
            ],
        };
        let spans = build_traces_with_stats(
            [0x42; 16],
            1_700_000_000_000_000_000,
            &[joined_sample()],
            &[entry],
        )
        .0;
        let root = &spans[0];
        let server_sum: u64 = spans
            .iter()
            .filter(|s| s.name.starts_with("server."))
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(server_sum, 250 + 50 + 30 + 90 + 30);
        let transport_or_pack = spans
            .iter()
            .find(|s| s.name == "server.frame.pack_send")
            .unwrap();
        assert_eq!(transport_or_pack.events.len(), 2);
        let loss = &transport_or_pack.events[0];
        let ack = &transport_or_pack.events[1];
        assert_eq!(loss.name, "ghostframe.server.loss");
        assert_eq!(ack.name, "ghostframe.server.ack");
        let frame_start = root.start_unix_nano + 300 * 1_000;
        assert_eq!(loss.time_unix_nano, frame_start + 40 * 1_000);
        assert_eq!(ack.time_unix_nano, frame_start + 80 * 1_000);
        assert!(loss.time_unix_nano >= root.start_unix_nano);
        assert!(ack.time_unix_nano <= root.end_unix_nano);
        let attrs = |event: &SpanEvent| -> Vec<(String, AttrValue)> {
            event
                .attributes
                .iter()
                .map(|a| (a.key.clone(), a.value.clone()))
                .collect()
        };
        assert_eq!(
            attrs(loss),
            vec![
                (
                    "ghostframe.event".to_string(),
                    AttrValue::String("loss".to_string())
                ),
                ("ghostframe.offset_us".to_string(), AttrValue::Int(40)),
                ("bundle_seq".to_string(), AttrValue::Int(7)),
                ("reason".to_string(), AttrValue::Int(1)),
            ]
        );
        assert_eq!(
            attrs(ack),
            vec![
                (
                    "ghostframe.event".to_string(),
                    AttrValue::String("ack".to_string())
                ),
                ("ghostframe.offset_us".to_string(), AttrValue::Int(80)),
                ("bundle_seq".to_string(), AttrValue::Int(7)),
                ("late".to_string(), AttrValue::Bool(true)),
                ("complete".to_string(), AttrValue::Bool(true)),
            ]
        );
        for e in &transport_or_pack.events {
            for a in &e.attributes {
                assert!(matches!(
                    a.key.as_str(),
                    "ghostframe.event"
                        | "ghostframe.offset_us"
                        | "bundle_seq"
                        | "reason"
                        | "block_id"
                        | "block_k"
                        | "block_r"
                        | "late"
                        | "complete"
                ));
            }
        }
    }

    #[test]
    fn input_handling_stage_is_exported_before_capture_wait_without_changing_echo() {
        let anchor = 5_000_000u64;
        let mut record = joined_record();
        record.input_us = Some(25);
        let entry = ServerTraceEntry {
            record,
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 40,
                bundle_seq: Some(7),
                reason: Some(1),
                ..Default::default()
            }],
        };
        let sample = joined_sample();
        let spans = client_anchored_spans(&sample, Some(&entry), anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names[0], ROOT_NAME);
        assert_eq!(names[1], "server.input.receive_inject");
        assert_eq!(names[2], "server.capture.wait");
        let input_span = &spans[1];
        assert_eq!(
            (input_span.end_unix_nano - input_span.start_unix_nano) / 1_000,
            25
        );
        assert_eq!(input_span.start_unix_nano, anchor);
        assert_eq!(spans[2].start_unix_nano, input_span.end_unix_nano);
        let root = &spans[0];
        let server_us = root
            .attributes
            .iter()
            .find(|a| a.key == "ghostframe.server_us")
            .unwrap();
        assert_eq!(server_us.value, AttrValue::Int(500));
        assert_eq!(
            spans[2].end_unix_nano - spans[2].start_unix_nano,
            250 * 1_000
        );
        let pack = spans
            .iter()
            .find(|s| s.name == "server.frame.pack_send")
            .unwrap();
        assert_eq!(pack.events.len(), 1);
        assert_eq!(
            pack.events[0].time_unix_nano,
            anchor + 300 * 1_000 + 40 * 1_000,
            "input handling shifts children but preserves the event anchor"
        );

        let no_input = ServerTraceEntry::new(joined_record());
        let baseline = client_anchored_spans(&sample, Some(&no_input), anchor);
        let gap = |spans: &[SpanRecord]| {
            let s = spans.iter().find(|s| s.name == "transport.gap").unwrap();
            (s.end_unix_nano - s.start_unix_nano) / 1_000
        };
        assert_eq!(gap(&baseline), gap(&spans) + 25);
    }

    #[test]
    fn producer_capture_is_clipped_to_capture_wait_and_counted_once() {
        let anchor = 5_000_000u64;
        let mut record = joined_record();
        record.capture_done_us = Some(5_000);
        record.analyze_us = None;
        record.encode_us = None;
        record.pack_us = None;
        record.send_us = None;
        let entry = ServerTraceEntry::new(record);
        let spans = client_anchored_spans(&joined_sample(), Some(&entry), anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![ROOT_NAME, "server.frame.capture", "transport.gap"],
            "capture cannot exceed the echo wait it overlaps"
        );
        let capture = &spans[1];
        assert_eq!(
            (capture.end_unix_nano - capture.start_unix_nano) / 1_000,
            300
        );
        assert_eq!(capture.start_unix_nano, anchor);
    }

    #[test]
    fn events_fall_back_to_root_when_no_gap_or_pack_span_exists() {
        let anchor = 5_000_000u64;
        let sample = TraceSample {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            total_us: 500,
            server_us: 500,
            stages: [300, 200],
            captured_at_us: 1_000,
            presented_at_us: 2_000,
            client: Default::default(),
        };
        let entry = ServerTraceEntry {
            record: ServerTraceRecord {
                frame_seq: 42,
                input_echo: 1_000,
                stages: [300, 200],
                ..Default::default()
            },
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 40,
                bundle_seq: Some(7),
                reason: Some(1),
                ..Default::default()
            }],
        };
        let spans = client_anchored_spans(&sample, Some(&entry), anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![ROOT_NAME, "server.capture.wait", "server.frame.capture"],
            "no positive transport gap exists"
        );
        assert_eq!(spans[0].events.len(), 1);
        assert_eq!(spans[0].events[0].name, "ghostframe.server.loss");
        assert_eq!(spans[0].events[0].time_unix_nano, anchor + 340 * 1_000);
    }

    #[test]
    fn absent_fine_stages_stay_omitted_and_events_still_attach_to_transport_gap() {
        let mut record = joined_record();
        record.capture_done_us = None;
        record.analyze_us = None;
        record.encode_us = None;
        record.pack_us = None;
        record.send_us = None;
        record.bundle_seq = None;
        let entry = ServerTraceEntry {
            record,
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 40,
                bundle_seq: Some(7),
                reason: Some(1),
                ..Default::default()
            }],
        };
        let spans = build_traces_with_stats(
            [0x42; 16],
            1_700_000_000_000_000_000,
            &[joined_sample()],
            &[entry],
        )
        .0;
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ROOT_NAME,
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap"
            ],
            "unmeasured fine stages are omitted, not zero-filled"
        );
        let gap = spans.iter().find(|s| s.name == "transport.gap").unwrap();
        assert_eq!(gap.events.len(), 1);
        assert_eq!(gap.events[0].name, "ghostframe.server.loss");
        let root = &spans[0];
        assert_eq!(
            gap.events[0].time_unix_nano,
            root.start_unix_nano + 300 * 1_000 + 40 * 1_000,
            "event offset is measured from the frame's capture-start mark"
        );
        assert!(gap.events[0].time_unix_nano >= root.start_unix_nano);
        assert!(gap.events[0].time_unix_nano <= root.end_unix_nano);
        let event_attrs: Vec<(String, AttrValue)> = gap.events[0]
            .attributes
            .iter()
            .map(|a| (a.key.clone(), a.value.clone()))
            .collect();
        assert_eq!(
            event_attrs,
            vec![
                (
                    "ghostframe.event".to_string(),
                    AttrValue::String("loss".to_string())
                ),
                ("ghostframe.offset_us".to_string(), AttrValue::Int(40)),
                ("bundle_seq".to_string(), AttrValue::Int(7)),
                ("reason".to_string(), AttrValue::Int(1)),
            ]
        );
    }

    #[test]
    fn build_traces_joins_by_frame_and_echo_and_skips_server_only_records() {
        let salt = [0x42; 16];
        let anchor = 1_700_000_000_000_000_000u64;
        let samples = vec![
            joined_sample(),
            TraceSample {
                frame_seq: 43,
                input_echo: 2_000,
                total_us: 800,
                server_us: 100,
                stages: [40, 60],
                ..joined_sample()
            },
        ];
        let mut orphan = joined_record();
        orphan.frame_seq = 99;
        orphan.input_echo = 9_999;
        let records = vec![
            ServerTraceEntry::new(joined_record()),
            ServerTraceEntry::new(orphan),
        ];

        let (spans, stats) = build_traces_with_stats(salt, anchor, &samples, &records);
        assert_eq!(stats.traces, 2);
        assert_eq!(stats.joined, 1);
        assert_eq!(stats.client_only, 1);
        assert_eq!(stats.server_only, 1, "orphan server record is skipped");

        let roots: Vec<&SpanRecord> = spans.iter().filter(|span| span.name == ROOT_NAME).collect();
        assert_eq!(roots.len(), 2, "one trace per client sample, never a fake");
        let root = roots[0];
        assert_eq!(root.trace_id, trace_id_for(salt, 42, 1_000));
        assert_eq!(root.end_unix_nano, anchor, "trace ends at bundle anchor");
        assert_eq!(root.start_unix_nano, anchor - 1_000_000);
        assert_eq!(root.end_unix_nano - root.start_unix_nano, 1_000_000);
        assert_eq!(roots[1].trace_id, trace_id_for(salt, 43, 2_000));
        assert_eq!(roots[1].end_unix_nano, anchor);
        assert_eq!(roots[1].start_unix_nano, anchor - 800_000);

        let first: Vec<&SpanRecord> = spans
            .iter()
            .filter(|span| span.trace_id == root.trace_id)
            .collect();
        let names: Vec<&str> = first.iter().map(|span| span.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ROOT_NAME,
                "server.capture.wait",
                "server.frame.capture",
                "server.frame.analyze",
                "server.frame.encode",
                "server.frame.pack_send",
                "transport.gap"
            ]
        );
        let server_sum: u64 = first
            .iter()
            .filter(|span| span.name.starts_with("server."))
            .map(|span| (span.end_unix_nano - span.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(server_sum, 450);
        let child_sum: u64 = first[1..]
            .iter()
            .map(|span| (span.end_unix_nano - span.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(child_sum, 1_000);
        let pack = first
            .iter()
            .find(|span| span.name == "server.frame.pack_send")
            .unwrap();
        assert!(
            !pack
                .attributes
                .iter()
                .any(|attr| attr.key == "ghostframe.bundle_seq"),
            "bundle_seq is not in the strict trace attribute allowlist"
        );
        for span in &first {
            for attr in &span.attributes {
                assert!(
                    matches!(
                        attr.key.as_str(),
                        "ghostframe.clock"
                            | "ghostframe.echo_source"
                            | "ghostframe.server_us"
                            | "ghostframe.network_client_us"
                            | "ghostframe.total_us"
                            | "ghostframe.frame_seq"
                            | "ghostframe.input_echo"
                            | "ghostframe.stage"
                            | "ghostframe.codec"
                            | "ghostframe.decoder"
                            | "ghostframe.present_latch_us"
                            | "ghostframe.timing_clipped"
                    ),
                    "unexpected trace attribute {}",
                    attr.key
                );
            }
        }
        let second_root = roots[1];
        let second: Vec<&SpanRecord> = spans
            .iter()
            .filter(|span| span.trace_id == second_root.trace_id)
            .collect();
        let second_names: Vec<&str> = second.iter().map(|span| span.name.as_str()).collect();
        assert_eq!(
            second_names,
            vec![
                ROOT_NAME,
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap"
            ],
            "missing server record still yields a client-only trace"
        );
    }

    #[test]
    fn build_traces_is_salted_by_the_ephemeral_bundle_salt_and_handles_none() {
        let anchor = 5_000_000u64;
        let samples = vec![joined_sample()];
        let records = vec![ServerTraceEntry::new(joined_record())];
        let a = build_traces([1; 16], anchor, &samples, &records);
        let b = build_traces([1; 16], anchor, &samples, &records);
        let c = build_traces([2; 16], anchor, &samples, &records);
        assert_eq!(a, b);
        assert_ne!(a[0].trace_id, c[0].trace_id);
        assert_eq!(a[0].trace_id, trace_id_for([1; 16], 42, 1_000));

        let (empty, stats) = build_traces_with_stats([3; 16], anchor, &[], &records);
        assert!(
            empty.is_empty(),
            "server-only records never fabricate traces"
        );
        assert_eq!(stats.traces, 0);
        assert_eq!(stats.server_only, 1);

        let (client_only, stats) = build_traces_with_stats([3; 16], anchor, &samples, &[]);
        assert_eq!(client_only[0].trace_id, trace_id_for([3; 16], 42, 1_000));
        assert_eq!(stats.client_only, 1);
        assert_eq!(stats.joined, 0);
    }

    #[test]
    fn bundle_salt_reads_sixteen_bytes() {
        let salt = bundle_salt().expect("urandom available");
        assert_eq!(salt.len(), 16);
        assert_ne!(salt, [0u8; 16]);
    }

    fn staged_sample() -> TraceSample {
        let mut s = sample();
        s.client = ClientStages {
            receive_us: Some(120),
            decode_queue_us: Some(30),
            decode_us: Some(140),
            render_us: Some(80),
            present_us: Some(45),
            present_latch_us: Some(6),
            codec: TraceCodec::H264,
            decoder: TraceDecoder::WebCodecs,
        };
        s
    }

    #[test]
    fn client_stages_fill_the_tail_and_leave_legacy_gap() {
        let anchor = 5_000_000;
        let spans = client_anchored_spans(&sample(), None, anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ROOT_NAME,
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap"
            ]
        );

        let spans = client_anchored_spans(&staged_sample(), None, anchor);
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ROOT_NAME,
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap",
                "client.transport.receive",
                "client.decode.queue",
                "client.decode",
                "client.render",
                "client.present",
            ]
        );
        let client_sum: u64 = spans
            .iter()
            .filter(|s| s.name.starts_with("client."))
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(client_sum, 120 + 30 + 140 + 80 + 45);
        let present = spans.iter().find(|s| s.name == "client.present").unwrap();
        assert_eq!(present.end_unix_nano, spans[0].end_unix_nano);
        assert!(
            present.attributes.iter().any(|a| {
                a.key == "ghostframe.present_latch_us" && a.value == AttrValue::Int(6)
            })
        );
        let decode = spans.iter().find(|s| s.name == "client.decode").unwrap();
        assert!(decode.attributes.iter().any(|a| {
            a.key == "ghostframe.decoder" && a.value == AttrValue::String("webcodecs".into())
        }));
        assert!(decode.attributes.iter().all(|a| matches!(
            a.key.as_str(),
            "ghostframe.stage" | "ghostframe.codec" | "ghostframe.decoder"
        )));
    }

    #[test]
    fn overlong_client_stages_clamp_with_flag_without_changing_echo() {
        let mut s = sample();
        s.total_us = 100;
        s.server_us = 20;
        s.stages = [10, 10];
        s.client = ClientStages {
            receive_us: Some(200),
            decode_queue_us: None,
            decode_us: Some(150),
            render_us: None,
            present_us: Some(100),
            present_latch_us: None,
            codec: TraceCodec::Tile,
            decoder: TraceDecoder::CpuTile,
        };
        let spans = client_anchored_spans(&s, None, 7_000);
        let root = &spans[0];
        assert_eq!(root.end_unix_nano - root.start_unix_nano, 100_000);
        assert!(
            root.attributes
                .iter()
                .any(|a| a.key == "ghostframe.timing_clipped")
        );
        let children_sum: u64 = spans[1..]
            .iter()
            .map(|s| (s.end_unix_nano - s.start_unix_nano) / 1_000)
            .sum();
        assert_eq!(children_sum, 100);
        assert!(
            spans
                .iter()
                .all(|s| s.start_unix_nano >= root.start_unix_nano
                    && s.end_unix_nano <= root.end_unix_nano)
        );
    }
}
