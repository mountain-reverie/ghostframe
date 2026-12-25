// SPDX-License-Identifier: AGPL-3.0-or-later
//! Privacy-safe numeric snapshot of a running server.
//!
//! The snapshot is the payload of the local same-UID diagnostics control
//! socket's `snapshot` command. It contains only allowlisted counts and
//! gauges: no hostnames, paths, user IDs, secrets, keysyms, coordinates or
//! pixels. `recent_traces` is filled from the server trace ring only while the
//! runtime diagnostics gate is capturing the same generation the records
//! belong to.

use serde::{Deserialize, Serialize};

use crate::transport::io_bridge::{BridgeSnapshot, TraceSnapshot};

pub use ghostframe_diagnostics::trace::{
    ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
};

/// Wall-clock milliseconds since the Unix epoch, the clock the process-local
/// diagnostics runtime gate uses (`ghostframe-server` and the native client
/// control surface).
#[cfg(test)]
pub(crate) fn wall_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// A point-in-time, privacy-safe view of the server's diagnostics counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticSnapshot {
    pub connected_sessions: usize,
    pub wire_epoch: u16,
    pub bwe_bitrate_bps: u64,
    pub capacity_bps: u64,
    pub send_errs: u64,
    pub emitter_loss_path_resends: u64,
    pub emitter_retransmit_attempts: u64,
    pub emitter_ack_hit: u64,
    pub emitter_nack_hit: u64,
    pub h264_stalled: bool,
    pub h264_frame_acks_received: u64,
    pub transport_cwnd: u64,
    pub transport_lost_packets: u64,
    pub probes_completed: u64,
    pub probes_abandoned: u64,
    /// Total ACK-arrival latency samples over the critical and refinement
    /// tiers (`last_sent_at -> ACK`).
    pub ack_latency_count: u64,
    /// Total queued ACK-latency samples over both tiers (`queued_at -> ACK`).
    pub queued_ack_latency_count: u64,
    /// Populated by the server trace ring while capture is active; empty
    /// when off, expired or from another generation.
    #[serde(default)]
    pub recent_traces: Vec<ServerTraceEntry>,
    /// Trace events dropped past the per-frame cap while capture is active.
    #[serde(default)]
    pub recent_trace_events_dropped: u64,
    /// Capture generation `recent_traces` belongs to (internal, not exported
    /// in JSON). Kept alongside the snapshot so a control request served
    /// while the capture loop is parked can still reject stale records.
    #[serde(skip)]
    pub recent_traces_generation: Option<u64>,
}

impl DiagnosticSnapshot {
    /// Convert the bridge's published counters and the connected-session
    /// watch into the snapshot payload. Every field comes from its own
    /// source so a mis-wired field is visible in tests.
    pub(crate) fn from_bridge(snapshot: &BridgeSnapshot, connected_sessions: usize) -> Self {
        let (ack_critical, ack_refinement) = snapshot.latency;
        let (queued_critical, queued_refinement) = snapshot.queued_latency;
        Self {
            connected_sessions,
            wire_epoch: ghostframe_protocol::WIRE_EPOCH,
            bwe_bitrate_bps: snapshot.bwe.bitrate_bps,
            capacity_bps: snapshot.capacity_bps,
            send_errs: snapshot.send_errs,
            emitter_loss_path_resends: snapshot.emitter.loss_path_resends,
            emitter_retransmit_attempts: snapshot.emitter.retransmit_attempts_total,
            emitter_ack_hit: snapshot.emitter.ack_hit,
            emitter_nack_hit: snapshot.emitter.nack_hit,
            h264_stalled: snapshot.h264.stalled,
            h264_frame_acks_received: snapshot.h264.frame_acks_received,
            transport_cwnd: snapshot.transport.cwnd,
            transport_lost_packets: snapshot.transport.lost_packets,
            probes_completed: snapshot.probes.0,
            probes_abandoned: snapshot.probes.1,
            ack_latency_count: ack_critical.count.saturating_add(ack_refinement.count),
            queued_ack_latency_count: queued_critical
                .count
                .saturating_add(queued_refinement.count),
            recent_traces: Vec::new(),
            recent_trace_events_dropped: 0,
            recent_traces_generation: None,
        }
    }

    /// Attach the published trace ring only when the runtime gate is still
    /// capturing the same generation the records belong to. Disabled,
    /// expired and re-enabled generations therefore never expose old records
    /// even before the bridge's next turn clears its ring.
    pub(crate) fn attach_recent_traces(
        &mut self,
        diagnostics: Option<&ghostframe_diagnostics::Diagnostics>,
        trace: &TraceSnapshot,
    ) {
        let capturing = diagnostics
            .and_then(|d| d.capturing_status())
            .map(|s| s.generation);
        if capturing.is_some() && capturing == trace.generation {
            self.recent_traces = trace.recent_traces.clone();
            self.recent_trace_events_dropped = trace.recent_trace_events_dropped;
            self.recent_traces_generation = capturing;
        } else {
            self.recent_traces.clear();
            self.recent_trace_events_dropped = 0;
            self.recent_traces_generation = None;
        }
    }

    /// Drop `recent_traces` unless `diagnostics` is still capturing the same
    /// generation the records were attached for. Used by the control handler
    /// when the capture loop has not refreshed the shared snapshot (for
    /// example, no client is connected and it is parked): disable, clear, TTL
    /// expiry and a re-enable with a new generation must never expose old
    /// records.
    pub fn filter_recent_traces(
        &mut self,
        diagnostics: &ghostframe_diagnostics::Diagnostics,
        now_ms: u64,
    ) {
        let _ = now_ms;
        let live = diagnostics.capturing_status().map(|s| s.generation);
        if live.is_none() || live != self.recent_traces_generation {
            self.recent_traces.clear();
            self.recent_trace_events_dropped = 0;
            self.recent_traces_generation = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::io_bridge::TierLatencyStats;

    #[test]
    fn each_snapshot_field_comes_from_its_own_source() {
        let mut b = BridgeSnapshot::initial(std::time::Instant::now());
        b.bwe.bitrate_bps = 101;
        b.capacity_bps = 102;
        b.send_errs = 103;
        b.emitter.loss_path_resends = 104;
        b.emitter.retransmit_attempts_total = 105;
        b.emitter.ack_hit = 106;
        b.emitter.nack_hit = 107;
        b.h264.stalled = true;
        b.h264.frame_acks_received = 108;
        b.transport.cwnd = 109;
        b.transport.lost_packets = 110;
        b.probes = (111, 112);
        b.latency = (
            TierLatencyStats {
                count: 113,
                ..Default::default()
            },
            TierLatencyStats {
                count: 114,
                ..Default::default()
            },
        );
        b.queued_latency = (
            TierLatencyStats {
                count: 115,
                ..Default::default()
            },
            TierLatencyStats {
                count: 116,
                ..Default::default()
            },
        );
        let d = DiagnosticSnapshot::from_bridge(&b, 117);
        assert_eq!(d.connected_sessions, 117);
        assert_eq!(d.wire_epoch, ghostframe_protocol::WIRE_EPOCH);
        assert_eq!(d.bwe_bitrate_bps, 101);
        assert_eq!(d.capacity_bps, 102);
        assert_eq!(d.send_errs, 103);
        assert_eq!(d.emitter_loss_path_resends, 104);
        assert_eq!(d.emitter_retransmit_attempts, 105);
        assert_eq!(d.emitter_ack_hit, 106);
        assert_eq!(d.emitter_nack_hit, 107);
        assert!(d.h264_stalled);
        assert_eq!(d.h264_frame_acks_received, 108);
        assert_eq!(d.transport_cwnd, 109);
        assert_eq!(d.transport_lost_packets, 110);
        assert_eq!(d.probes_completed, 111);
        assert_eq!(d.probes_abandoned, 112);
        assert_eq!(d.ack_latency_count, 227, "113 + 114");
        assert_eq!(d.queued_ack_latency_count, 231, "115 + 116");
        assert!(d.recent_traces.is_empty());
    }

    #[test]
    fn default_is_numeric_only_and_json_friendly() {
        let d = DiagnosticSnapshot::default();
        assert_eq!(d.connected_sessions, 0);
        assert_eq!(d.wire_epoch, 0);
        assert!(!d.h264_stalled);
        assert!(d.recent_traces.is_empty());

        let v = serde_json::to_value(&d).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 19, "only the allowlisted fields are present");
        for key in [
            "connected_sessions",
            "wire_epoch",
            "bwe_bitrate_bps",
            "capacity_bps",
            "send_errs",
            "emitter_loss_path_resends",
            "emitter_retransmit_attempts",
            "emitter_ack_hit",
            "emitter_nack_hit",
            "h264_stalled",
            "h264_frame_acks_received",
            "transport_cwnd",
            "transport_lost_packets",
            "probes_completed",
            "probes_abandoned",
            "ack_latency_count",
            "queued_ack_latency_count",
            "recent_traces",
            "recent_trace_events_dropped",
        ] {
            assert!(obj.contains_key(key), "missing {key}");
        }
        assert_eq!(obj["recent_traces"], serde_json::json!([]));
        assert_eq!(obj["recent_trace_events_dropped"], 0);
        assert!(only_numeric(&v), "no strings or free-form values: {v}");

        fn only_numeric(v: &serde_json::Value) -> bool {
            match v {
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_) => true,
                serde_json::Value::Array(a) => a.iter().all(only_numeric),
                serde_json::Value::Object(o) => o.values().all(only_numeric),
                serde_json::Value::String(_) => false,
            }
        }
    }

    #[test]
    fn recent_traces_attach_only_for_the_live_capturing_generation() {
        let diag = ghostframe_diagnostics::Diagnostics::new(0);
        let s = diag.enable(wall_now_ms(), Some(60_000));
        let record = ServerTraceRecord {
            frame_seq: 17,
            input_echo: 1_234,
            echo_source: 1,
            capture_us: 56_789,
            stages: [120, 340],
            ..Default::default()
        };
        let trace = TraceSnapshot {
            generation: Some(s.generation),
            recent_traces: vec![ServerTraceEntry::new(record)],
            recent_trace_events_dropped: 0,
        };
        let mut d = DiagnosticSnapshot::default();
        d.attach_recent_traces(Some(&diag), &trace);
        assert_eq!(d.recent_traces, vec![ServerTraceEntry::new(record)]);
        let v = serde_json::to_value(&d).unwrap();
        let t = &v["recent_traces"][0];
        assert_eq!(t["frame_seq"], 17);
        assert_eq!(t["input_echo"], 1_234);
        assert_eq!(t["echo_source"], 1);
        assert_eq!(t["capture_us"], 56_789);
        assert_eq!(t["stages"], serde_json::json!([120, 340]));
        assert_eq!(t["capture_done_us"], serde_json::Value::Null);
        assert_eq!(t["bundle_seq"], serde_json::Value::Null);

        // A different generation (re-enabled) must not expose the old ring.
        let stale = TraceSnapshot {
            generation: Some(s.generation.wrapping_sub(1)),
            recent_traces: vec![ServerTraceEntry::new(record)],
            recent_trace_events_dropped: 0,
        };
        d.attach_recent_traces(Some(&diag), &stale);
        assert!(d.recent_traces.is_empty());

        // Disabled or expired clears the snapshot payload even if the bridge
        // has not published its next (cleared) turn yet.
        d.attach_recent_traces(Some(&diag), &trace);
        assert_eq!(d.recent_traces, vec![ServerTraceEntry::new(record)]);
        diag.disable(wall_now_ms());
        d.attach_recent_traces(Some(&diag), &trace);
        assert!(d.recent_traces.is_empty());
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tick = std::sync::Arc::clone(&ticks);
        let expired = ghostframe_diagnostics::Diagnostics::with_monotonic_clock(move || {
            tick.load(std::sync::atomic::Ordering::Relaxed)
        });
        expired.enable(1, Some(1000));
        ticks.store(1000, std::sync::atomic::Ordering::Relaxed);
        d.attach_recent_traces(Some(&expired), &trace);
        assert!(d.recent_traces.is_empty());
    }

    fn sample_record() -> ServerTraceRecord {
        ServerTraceRecord {
            frame_seq: 42,
            input_echo: 1_000,
            echo_source: 0,
            capture_us: 123,
            stages: [300, 200],
            ..Default::default()
        }
    }

    fn loss_event() -> ServerTraceEvent {
        ServerTraceEvent {
            kind: TraceEventKind::Loss,
            offset_us: 40,
            bundle_seq: Some(7),
            reason: Some(1),
            ..Default::default()
        }
    }

    #[test]
    fn older_snapshots_without_trace_fields_still_deserialize() {
        let snapshot: DiagnosticSnapshot = serde_json::from_value(serde_json::json!({
            "connected_sessions": 1,
            "wire_epoch": 3,
            "bwe_bitrate_bps": 0,
            "capacity_bps": 0,
            "send_errs": 0,
            "emitter_loss_path_resends": 0,
            "emitter_retransmit_attempts": 0,
            "emitter_ack_hit": 0,
            "emitter_nack_hit": 0,
            "h264_stalled": false,
            "h264_frame_acks_received": 0,
            "transport_cwnd": 0,
            "transport_lost_packets": 0,
            "probes_completed": 0,
            "probes_abandoned": 0,
            "ack_latency_count": 0,
            "queued_ack_latency_count": 0
        }))
        .expect("older snapshots without the trace fields parse");
        assert_eq!(snapshot.connected_sessions, 1);
        assert!(snapshot.recent_traces.is_empty());
        assert_eq!(snapshot.recent_trace_events_dropped, 0);
    }

    #[test]
    fn recent_traces_keep_events_and_drop_them_on_generation_change() {
        let diag = ghostframe_diagnostics::Diagnostics::new(0);
        let s = diag.enable(wall_now_ms(), Some(60_000));
        let entry = ServerTraceEntry {
            record: sample_record(),
            events: vec![loss_event()],
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["events"][0]["kind"], "loss");
        assert!(v.get("record").is_none());

        let trace_entry = ServerTraceEntry {
            record: sample_record(),
            events: vec![loss_event()],
        };
        let trace = TraceSnapshot {
            generation: Some(s.generation),
            recent_traces: vec![trace_entry.clone()],
            recent_trace_events_dropped: 4,
        };
        let mut d = DiagnosticSnapshot::default();
        d.attach_recent_traces(Some(&diag), &trace);
        assert_eq!(
            d.recent_traces,
            vec![trace_entry.clone()],
            "entries and their events are cloned verbatim"
        );
        assert_eq!(d.recent_trace_events_dropped, 4);
        let live = serde_json::to_value(&d).unwrap();
        assert_eq!(live["recent_traces"][0]["events"][0]["kind"], "loss");
        assert_eq!(live["recent_trace_events_dropped"], 4);
        assert!(live["recent_traces"][0].get("record").is_none());

        let stale = TraceSnapshot {
            generation: Some(s.generation.wrapping_sub(1)),
            recent_traces: vec![trace_entry.clone()],
            recent_trace_events_dropped: 0,
        };
        d.attach_recent_traces(Some(&diag), &stale);
        assert!(d.recent_traces.is_empty());
        assert_eq!(d.recent_trace_events_dropped, 0);

        d.attach_recent_traces(Some(&diag), &trace);
        assert_eq!(d.recent_traces, vec![trace_entry]);
        diag.disable(wall_now_ms());
        d.attach_recent_traces(Some(&diag), &trace);
        assert!(d.recent_traces.is_empty());
    }
}
