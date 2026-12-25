// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostics runtime gate, local control protocol, snapshot types, OTLP
//! JSONL encoders, redaction and diagnostic bundles.

pub mod bundle;
pub mod control;
pub mod otel;
pub mod redact;
pub mod runtime;
pub mod snapshot;
pub mod trace;

pub use bundle::{Bundle, FileInfo, Manifest};
pub use control::{
    ControlRequest, ControlResponse, client_socket_path, ensure_socket_dir, same_uid, send_unix,
    server_socket_path, socket_dir, write_response,
};
pub use otel::{
    AttrValue, KeyValue, LogRecord, Metric, MetricKind, MetricPoint, Resource, SpanEvent,
    SpanRecord, logs_jsonl_line, metrics_jsonl_line, resource, traces_jsonl_line,
};
pub use redact::{TokenKind, TokenTable};
pub use runtime::{
    CaptureStatus, CollectionLease, DEFAULT_CAPTURE_TTL_MS, Diagnostics, MAX_CAPTURE_TTL_MS, Mode,
};
pub use snapshot::{Snapshot, SnapshotSource};
pub use trace::{
    ClientStages, FixedRing, SERVER_TRACE_RING_CAPACITY, ServerTraceEntry, ServerTraceEvent,
    ServerTraceRecord, TraceCodec, TraceDecoder, TraceEventKind, TraceJoinStats, TraceRing,
    TraceSample, build_traces, build_traces_with_stats, bundle_salt, client_anchored_spans,
    client_anchored_spans_with_salt, span_id_for, trace_id_for,
};
