// SPDX-License-Identifier: MIT OR Apache-2.0
//! Input-to-display trace model, IDs and client-anchored OTLP span assembly.
//!
//! The plain schema types live in `ghostframe-client-core::trace` so the
//! browser client can share exactly the same definitions without depending on
//! this crate's bundle/OTel tooling. This module re-exports them and adds the
//! server-side record and the client-anchored span layout.

pub use ghostframe_client_core::trace::{
    FixedRing, TRACE_RING_CAPACITY, TraceRing, TraceSample, span_id_for, trace_id_for,
};

use crate::otel::{AttrValue, KeyValue, SpanRecord};

/// A server trace record for one echoed input/frame (the wire record's data).
/// In phase 1 only the echo fields are populated; the finer stage durations
/// stay `None` until Phase 2 measures them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServerTraceRecord {
    pub frame_seq: u32,
    pub input_echo: u32,
    pub echo_source: u8,
    pub capture_us: u32,
    pub stages: [u32; 2],
    pub capture_done_us: Option<u32>,
    pub analyze_us: Option<u32>,
    pub encode_us: Option<u32>,
    pub pack_us: Option<u32>,
    pub send_us: Option<u32>,
    pub bundle_seq: Option<u32>,
}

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

/// Assemble the client-anchored OTLP spans for one echoed input.
///
/// The root starts at `anchor_unix_nano` and lasts `sample.total_us`. Only
/// stages with a measured duration get a span; missing optional server stages
/// are omitted rather than zero-filled. The unsplit network/client remainder
/// is one `transport.gap` span so children exactly cover the root within the
/// microsecond arithmetic of the echo.
pub fn client_anchored_spans(
    sample: &TraceSample,
    server: Option<&ServerTraceRecord>,
    anchor_unix_nano: u64,
) -> Vec<SpanRecord> {
    let total_ns = u64::from(sample.total_us).saturating_mul(1_000);
    let root_end = anchor_unix_nano.saturating_add(total_ns);
    let mut salt = [0u8; 16];
    let anchor_bytes = anchor_unix_nano.to_le_bytes();
    salt[..8].copy_from_slice(&anchor_bytes);
    salt[8..].copy_from_slice(&anchor_bytes);
    let trace_id = trace_id_for(salt, sample.frame_seq, sample.input_echo);
    let root_id = span_id_for(trace_id, 0);
    let network_client_us = sample.total_us.saturating_sub(sample.server_us);
    let root_attributes = vec![
        str_attr("ghostframe.clock", "client_anchored"),
        int_attr("ghostframe.echo_source", i64::from(sample.echo_source)),
        int_attr("ghostframe.server_us", i64::from(sample.server_us)),
        int_attr("ghostframe.network_client_us", i64::from(network_client_us)),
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
        STAGE_SERVER_INJECT,
        STAGE_CLIENT_RECEIVE,
        STAGE_CLIENT_DECODE,
        STAGE_CLIENT_RENDER,
        STAGE_CLIENT_PRESENT,
    );

    push(
        &mut spans,
        &mut cursor,
        "server.capture.wait",
        STAGE_SERVER_WAIT,
        sample.stages[0],
        Vec::new(),
    );

    let fine_stages = server.filter(|record| {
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
            record.capture_done_us.unwrap_or(0),
            Vec::new(),
        );
        push(
            &mut spans,
            &mut cursor,
            "server.frame.analyze",
            STAGE_SERVER_ANALYZE,
            record.analyze_us.unwrap_or(0),
            Vec::new(),
        );
        push(
            &mut spans,
            &mut cursor,
            "server.frame.encode",
            STAGE_SERVER_ENCODE,
            record.encode_us.unwrap_or(0),
            Vec::new(),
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
            Vec::new(),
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
            Vec::new(),
        );
    }

    let gap_us = ((root_end.saturating_sub(cursor)) / 1_000).min(u64::from(u32::MAX)) as u32;
    push(
        &mut spans,
        &mut cursor,
        "transport.gap",
        STAGE_TRANSPORT_GAP,
        gap_us,
        Vec::new(),
    );

    spans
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
            "server.capture.wait" => STAGE_SERVER_WAIT,
            "server.frame.capture" => STAGE_SERVER_CAPTURE,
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
        };
        let spans = client_anchored_spans(&sample(), Some(&record), anchor);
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
        assert_eq!(server_sum, 100 + 50 + 30 + 90 + 30);

        let mut partial = record;
        partial.capture_done_us = None;
        partial.analyze_us = None;
        partial.encode_us = None;
        partial.pack_us = None;
        partial.send_us = Some(40);
        let spans = client_anchored_spans(&sample(), Some(&partial), anchor);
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
        }
    }
}
