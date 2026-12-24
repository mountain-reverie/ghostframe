// SPDX-License-Identifier: AGPL-3.0-or-later
//! Privacy-safe numeric snapshot of a running server.
//!
//! The snapshot is the payload of the local same-UID diagnostics control
//! socket's `snapshot` command. It contains only allowlisted counts and
//! gauges: no hostnames, paths, user IDs, secrets, keysyms, coordinates or
//! pixels. `recent_traces` is filled by the server trace ring in a later task.

use serde::{Deserialize, Serialize};

use crate::transport::io_bridge::BridgeSnapshot;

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
    /// Populated by the server trace ring; empty until that lands.
    pub recent_traces: Vec<ServerTraceRecord>,
}

/// Anchor for one server-side input-to-display trace record. The fields are
/// added with the trace ring in Task 8.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTraceRecord {}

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
        assert_eq!(obj.len(), 18, "only the allowlisted fields are present");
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
        ] {
            assert!(obj.contains_key(key), "missing {key}");
        }
        assert_eq!(obj["recent_traces"], serde_json::json!([]));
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
}
