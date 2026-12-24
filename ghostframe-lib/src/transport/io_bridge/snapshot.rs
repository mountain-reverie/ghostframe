// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the browserless harness reads back from a running bridge.
//!
//! `IoBridge::run` owns the bridge for its whole life once `spawn_local`d, so
//! a plain `&self` accessor is unreachable from the harness, and the final
//! counters are wanted after the task is aborted. The bridge publishes one
//! [`BridgeSnapshot`] per turn into a `tokio::sync::watch` channel; the harness
//! takes a receiver *before* the move ([`IoBridge::snapshot_rx`]) and reads
//! `borrow()` while the scene runs (the estimate, the transport probe) or after
//! `abort()`: a `watch` receiver keeps the last value when the sender is dropped.
//!
//! One struct on one channel, instead of a separate `Arc<Mutex<..>>` cell with
//! its own getter for each value.
//!
//! The snapshot is published on **every** turn, not only when the bandwidth
//! estimator had a sample to drain: the harness reads it after `abort()` at a
//! point in virtual time it does not control relative to the loop, so it must
//! always hold *a* current snapshot.

use super::*;

/// The harness's view of a bridge at the end of its last turn.
#[derive(Debug, Clone)]
pub struct BridgeSnapshot {
    /// The bandwidth estimate and its inputs.
    pub bwe: crate::transport::bwe::BweSnapshot,
    /// The `capacity_bps` the classifier was last handed (what its bandwidth
    /// rule, repaint-drain gate and headroom guard read): the capacity
    /// tracker's value, or the estimate before the first feedback. Zero until
    /// the first path-stats update. Observability, so a harness can replay the
    /// classifier's own input rather than the raw estimate in `bwe`.
    pub capacity_bps: u64,
    /// Reliable-emitter counters: retransmits, NACKs, RTO fires. Kept apart
    /// from `bwe`: they are a reliability-layer concept, not an estimator's.
    pub emitter: crate::transport::reliable_emitter::emitter::EmitterStats,
    /// The H.264 transport counters (IDRs by cause, verdicts, holds, skipped
    /// frames, the ledger accounting).
    pub h264: H264Report,
    /// quinn path stats, send-queue depth and the client's feedback totals.
    pub transport: TransportProbe,
    /// Cumulative `send_datagram` failures, overwhelmingly `Blocked`: the
    /// signal that proves a scene provoked the back-pressure path.
    pub send_errs: u64,
    /// `(critical, refinement)` ACK latency, `last_sent_at -> ACK`.
    pub latency: (TierLatencyStats, TierLatencyStats),
    /// `(critical, refinement)` ACK latency, `queued_at -> ACK`: adds the
    /// scheduler's queueing delay that `latency` cannot see.
    pub queued_latency: (TierLatencyStats, TierLatencyStats),
    /// `(probes_completed, probes_abandoned)`: a scene reporting zero of both
    /// means the probe window never opened.
    pub probes: (u64, u64),
}

impl BridgeSnapshot {
    /// What a bridge reports before its first turn.
    pub(crate) fn initial(now: std::time::Instant) -> Self {
        Self {
            bwe: crate::transport::bwe::BweWrapper::new(
                crate::transport::bwe::BweWrapper::INITIAL_BPS,
                now,
            )
            .snapshot(),
            capacity_bps: 0,
            emitter: Default::default(),
            h264: H264Report::default(),
            transport: TransportProbe::default(),
            send_errs: 0,
            latency: Default::default(),
            queued_latency: Default::default(),
            probes: (0, 0),
        }
    }
}

impl IoBridge {
    /// A receiver on the bridge's snapshot. Take it *before* moving the bridge
    /// into a task; `borrow()` it while the scene runs, or after `abort()`.
    pub fn snapshot_rx(&self) -> watch::Receiver<BridgeSnapshot> {
        self.snapshot_tx.subscribe()
    }

    /// Publish this turn's snapshot. `send_replace` stores the value whether or
    /// not a receiver is alive, so the last one survives the sender's drop.
    pub(super) fn publish_snapshot(&mut self) {
        let mut emitter = self.wire.reliable_emitter.stats;
        emitter.cache_entries = self.wire.reliable_emitter.pending_cache_entries();
        // Harness-only detailed reports. `DiagnosticSnapshot::from_bridge`
        // reads only the cheap counters below, so production must not pay
        // `h264_refs_report` percentile sorts, `instrument_summary` or
        // `adapt_probe` to build a snapshot it does not read.
        #[cfg(any(test, feature = "browserless-harness"))]
        let (refs, probe_cache_fragments, instr, adapt) = (
            self.h264_refs_report(),
            self.wire.reliable_emitter.h264.len(),
            self.instrument_summary(),
            self.adapt_probe().unwrap_or_default(),
        );
        #[cfg(not(any(test, feature = "browserless-harness")))]
        let (refs, probe_cache_fragments, instr, adapt) = (
            Default::default(),
            0,
            Default::default(),
            Default::default(),
        );
        let snapshot = BridgeSnapshot {
            bwe: self.rate.bwe.snapshot(),
            capacity_bps: self.mode.adaptation_context.capacity_bps,
            emitter,
            h264: H264Report {
                stats: self.h264.stats,
                // H.264 fragments only: a FEC repair frame is a ledger record
                // too, and is not an H.264 transmission (`tx_recorded`). The
                // scan is only for the harness; production diagnostics do not
                // pay it per turn.
                #[cfg(any(test, feature = "browserless-harness"))]
                ledger_records: self.loss.transmission_ledger.count_outstanding(|c| {
                    matches!(
                        c,
                        crate::transport::reliable_emitter::Content::H264Frag { .. }
                    )
                }),
                #[cfg(not(any(test, feature = "browserless-harness")))]
                ledger_records: 0,
                probe_cache_fragments,
                stalled: self.h264.stalled,
                refs,
                frame_acks_received: self.h264.frame_acks_received,
                frame_acks_malformed: self.h264.frame_acks_malformed,
                #[cfg(any(test, feature = "test-loss-injection"))]
                frame_acks_dropped: self.hooks.loss.frame_acks_dropped,
                #[cfg(not(any(test, feature = "test-loss-injection")))]
                frame_acks_dropped: 0,
                #[cfg(any(test, feature = "test-loss-injection"))]
                acks_blacked_out: self.hooks.loss.acks_blacked_out,
                #[cfg(not(any(test, feature = "test-loss-injection")))]
                acks_blacked_out: 0,
            },
            transport: TransportProbe {
                instr,
                adapt,
                ..self.telemetry.transport_probe
            },
            send_errs: self.wire.datagram_send_errs,
            latency: (
                self.telemetry.critical_latency_stats,
                self.telemetry.refinement_latency_stats,
            ),
            queued_latency: (
                self.telemetry.queued_critical_latency_stats,
                self.telemetry.queued_refinement_latency_stats,
            ),
            probes: (self.rate.probes_completed, self.rate.probes_abandoned),
        };
        self.snapshot_tx.send_replace(snapshot);
        self.publish_trace_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    fn bridge() -> IoBridge {
        let (ours, _peer) = UnixStream::pair().expect("pair");
        let server = QuicServer::new().expect("server");
        IoBridge::new_with_stream_for_test(ours, server)
    }

    /// The abort property: the harness reads after the bridge is gone, and sees
    /// the *last* turn's snapshot, not the first.
    #[tokio::test]
    async fn a_receiver_reads_the_last_snapshot_after_the_bridge_is_dropped() {
        let mut b = bridge();
        let rx = b.snapshot_rx();
        assert_eq!(rx.borrow().send_errs, 0, "the initial snapshot");
        b.wire.datagram_send_errs = 3;
        b.publish_snapshot();
        b.wire.datagram_send_errs = 7;
        b.rate.probes_completed = 2;
        b.publish_snapshot();
        drop(b);
        let s = rx.borrow();
        assert_eq!(s.send_errs, 7, "the second publish, not the first");
        assert_eq!(s.probes, (2, 0));
    }

    /// Every field reaches the snapshot from its own source: a field wired to
    /// the wrong counter would pass a test that sets one value.
    #[tokio::test]
    async fn each_field_is_published_from_its_own_source() {
        let mut b = bridge();
        let rx = b.snapshot_rx();
        b.wire.datagram_send_errs = 11;
        b.rate.probes_completed = 5;
        b.rate.probes_abandoned = 6;
        b.wire.reliable_emitter.stats.nack_hit = 13;
        b.h264.frame_acks_received = 17;
        b.h264.frame_acks_malformed = 23;
        b.hooks.loss.frame_acks_dropped = 29;
        b.hooks.loss.acks_blacked_out = 31;
        b.h264.stalled = true;
        b.telemetry.transport_probe.cwnd = 19;
        b.telemetry.instr.losses_declared = 37;
        // Four distinct pairs: a swap of the two tiers, or of the two
        // intervals, shows.
        b.telemetry.critical_latency_stats.count = 1;
        b.telemetry.refinement_latency_stats.count = 2;
        b.telemetry.queued_critical_latency_stats.count = 3;
        b.telemetry.queued_refinement_latency_stats.count = 4;
        b.publish_snapshot();
        let s = rx.borrow().clone();
        assert_eq!(s.send_errs, 11);
        assert_eq!(s.probes, (5, 6));
        assert_eq!(s.emitter.nack_hit, 13);
        assert_eq!(s.h264.frame_acks_received, 17);
        assert_eq!(s.h264.frame_acks_malformed, 23);
        assert_eq!(s.h264.frame_acks_dropped, 29);
        assert_eq!(s.h264.acks_blacked_out, 31);
        assert!(s.h264.stalled);
        assert_eq!(s.transport.cwnd, 19, "carried through `..transport_probe`");
        assert_eq!(
            s.transport.instr.ledger_losses_declared, 37,
            "`instr` is recomputed by `instrument_summary`, not carried"
        );
        assert_eq!(
            (s.latency.0.count, s.latency.1.count),
            (1, 2),
            "(critical, refinement)"
        );
        assert_eq!(
            (s.queued_latency.0.count, s.queued_latency.1.count),
            (3, 4),
            "(critical, refinement), queued_at -> ACK"
        );
        assert_eq!(s.bwe.bitrate_bps, b.rate.bwe.snapshot().bitrate_bps);
    }

    /// The snapshot goes out on every turn, through the production
    /// `post_turn`, with the BWE sample buffer empty (the bug the harness
    /// comment warns about: publishing only when the estimator had a sample
    /// leaves the final read stale).
    #[tokio::test]
    async fn post_turn_publishes_every_turn_even_with_no_bwe_samples() {
        let mut b = bridge();
        let rx = b.snapshot_rx();
        assert!(
            b.rate.bwe_samples_buffer.is_empty(),
            "premise: nothing to drain"
        );
        b.wire.datagram_send_errs = 41;
        b.post_turn().await.expect("post_turn");
        assert_eq!(rx.borrow().send_errs, 41);
        b.wire.datagram_send_errs = 43;
        b.post_turn().await.expect("post_turn");
        assert_eq!(rx.borrow().send_errs, 43, "the second turn replaced it");
    }
}
